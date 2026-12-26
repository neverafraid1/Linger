use super::*;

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
    pub(super) fn invalidate(&self) {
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
pub(super) struct ActiveSessionSnapshot {
    pub(super) generation: u64,
    pub(super) refreshed_at: Option<Instant>,
    pub(super) sessions: Vec<emby_db::models::SessionRow>,
}

impl ActiveSessionSnapshot {
    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
            && self
                .refreshed_at
                .is_some_and(|at| at.elapsed() < ACTIVE_SESSION_SNAPSHOT_TTL)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReportedHeartbeat {
    pub(crate) item_id: i64,
    // Keep the wire value separate from the late-bound active instance ID.
    pub(crate) play_session_id: Option<String>,
    pub(crate) paused: Option<bool>,
    pub(crate) method: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PlaybackRuntimeSnapshot {
    pub(crate) user_id: Uuid,
    pub(crate) item_id: i64,
    pub(crate) resolved_item_id: i64,
    pub(crate) series_id: Option<i64>,
    pub(crate) library_id: Option<i64>,
    pub(crate) media_source_id: Option<String>,
    pub(crate) play_session_id: Option<String>,
    pub(crate) last_position: Option<(i64, DateTime<Utc>)>,
    pub(crate) reported_heartbeat: Option<ReportedHeartbeat>,
    pub(crate) last_scrobble_report: Option<(i64, DateTime<Utc>, bool)>,
    pub(crate) last_audio_stream_index: Option<i32>,
    pub(crate) last_subtitle_stream_index: Option<i32>,
    pub(crate) run_time_ticks: Option<i64>,
    pub(crate) item_path: Option<String>,
    pub(crate) completed: bool,
}

impl PlaybackRuntimeSnapshot {
    pub(crate) fn playback_user(&self) -> Option<Uuid> {
        (!self.user_id.is_nil()).then_some(self.user_id)
    }

    fn matches(&self, item_id: Option<i64>, play_session_id: Option<&str>) -> bool {
        item_id.is_none_or(|id| id == self.item_id)
            && self
                .play_session_id
                .as_deref()
                .zip(play_session_id)
                .is_none_or(|(a, b)| a == b)
    }

    pub(crate) fn accept_position(
        &mut self,
        position_ticks: Option<i64>,
        reported_at: DateTime<Utc>,
    ) {
        if !self.completed
            && let Some(position) = position_ticks.filter(|pos| *pos > 0)
        {
            self.last_position = Some((position, reported_at));
        }
    }

    /// Completion supersedes any queued resume point. Only the first report
    /// for this instance should dispatch a scrobble stop.
    pub(crate) fn complete(&mut self) -> bool {
        self.last_position = None;
        !std::mem::replace(&mut self.completed, true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackReportKind {
    Start,
    Progress,
    Completion,
    Stop,
}

pub(crate) struct PlaybackTarget {
    pub(crate) item_id: i64,
    pub(crate) cached: Option<PlaybackRuntimeSnapshot>,
}

const STOPPED_INSTANCE_LIMIT: usize = 8;
const STOPPED_INSTANCE_TTL: Duration =
    Duration::from_secs(emby_core::playback_reporting::STOPPED_PLAYBACK_TTL_SECS as u64);

struct StoppedInstance {
    item_id: i64,
    play_session_id: Option<String>,
    recorded_at: Instant,
}

/// A session keeps its short stop history across starts and item switches.
/// Only the lifecycle lock holder may change the active instance.
pub(crate) struct PlaybackSessionRuntime {
    active: Option<PlaybackRuntimeSnapshot>,
    recently_stopped: VecDeque<StoppedInstance>,
    cached_at: Instant,
}

impl Default for PlaybackSessionRuntime {
    fn default() -> Self {
        Self {
            active: None,
            recently_stopped: VecDeque::new(),
            cached_at: Instant::now(),
        }
    }
}

impl PlaybackSessionRuntime {
    pub(crate) fn target(
        &self,
        kind: PlaybackReportKind,
        item_id: Option<i64>,
        play_session_id: Option<&str>,
        now: Instant,
    ) -> Option<PlaybackTarget> {
        let active = self.active.as_ref();
        let current = active.filter(|entry| entry.matches(item_id, play_session_id));
        // An explicit Start is authoritative. Otherwise reject an old instance
        // before binding a late ID or interpreting an omitted ItemId.
        let established = current
            .is_some_and(|entry| play_session_id.is_none() || entry.play_session_id.is_some());
        if kind != PlaybackReportKind::Start
            && !established
            && self.recently_stopped.iter().any(|stopped| {
                now.saturating_duration_since(stopped.recorded_at) <= STOPPED_INSTANCE_TTL
                    && item_id.is_none_or(|id| id == stopped.item_id)
                    && play_session_id
                        .is_none_or(|ps| stopped.play_session_id.as_deref() == Some(ps))
            })
        {
            return None;
        }
        if let Some(entry) = current {
            return Some(PlaybackTarget {
                item_id: entry.item_id,
                cached: Some(entry.clone()),
            });
        }
        let item_id = item_id?;
        // Only a fresh, explicitly identified progress-only item can
        // supersede live playback without a Start. Completion never switches.
        if let Some(entry) = active
            && kind != PlaybackReportKind::Start
            && (kind != PlaybackReportKind::Progress
                || entry.item_id == item_id
                || play_session_id.is_none()
                || entry.play_session_id.as_deref() == play_session_id)
        {
            return None;
        }
        Some(PlaybackTarget {
            item_id,
            cached: None,
        })
    }

    pub(crate) fn activate(&mut self, snapshot: PlaybackRuntimeSnapshot, now: Instant) {
        if let Some(previous) = self.active.take()
            && !previous.matches(Some(snapshot.item_id), snapshot.play_session_id.as_deref())
        {
            self.remember_stop(previous.item_id, previous.play_session_id, now);
        }
        self.active = Some(snapshot);
        self.cached_at = now;
    }

    pub(crate) fn finish(&mut self, item_id: i64, play_session_id: Option<String>, now: Instant) {
        if self
            .active
            .as_ref()
            .is_some_and(|entry| !entry.matches(Some(item_id), play_session_id.as_deref()))
        {
            return;
        }
        let previous = self.active.take();
        let id = play_session_id.or_else(|| previous.and_then(|entry| entry.play_session_id));
        self.remember_stop(item_id, id, now);
        self.cached_at = now;
    }

    fn remember_stop(&mut self, item_id: i64, play_session_id: Option<String>, now: Instant) {
        self.recently_stopped.truncate(STOPPED_INSTANCE_LIMIT - 1);
        self.recently_stopped.push_front(StoppedInstance {
            item_id,
            play_session_id,
            recorded_at: now,
        });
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

impl ApiState {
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

    pub(crate) fn playback_lifecycle_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.playback_lifecycle_locks
            .lock_for(session_id.to_string())
    }

    pub(crate) fn session_runtime_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.session_runtime_locks.lock_for(session_id.to_string())
    }

    pub(crate) fn cached_session_capabilities(&self, session_id: &str) -> Option<Arc<Value>> {
        self.session_capabilities
            .get(session_id)
            .map(|entry| entry.value().clone())
    }

    pub(crate) fn cache_session_capabilities(&self, session_id: &str, capabilities: Arc<Value>) {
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

    pub(crate) fn playback_target(
        &self,
        session_id: &str,
        kind: PlaybackReportKind,
        item_id: Option<i64>,
        play_session_id: Option<&str>,
    ) -> Option<PlaybackTarget> {
        let Some(runtime) = self.playback_runtimes.get(session_id) else {
            return Some(PlaybackTarget {
                item_id: item_id?,
                cached: None,
            });
        };
        runtime.target(kind, item_id, play_session_id, Instant::now())
    }

    fn update_playback_session(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut PlaybackSessionRuntime),
    ) {
        if let Some(mut runtime) = self.playback_runtimes.get_mut(session_id) {
            update(&mut runtime);
            return;
        }
        if self.playback_runtimes.len() >= PLAYBACK_ACTIVITY_CACHE_LIMIT
            && let Some(oldest) = self
                .playback_runtimes
                .iter()
                .min_by_key(|entry| entry.value().cached_at)
                .map(|entry| entry.key().clone())
        {
            self.playback_runtimes.remove(&oldest);
        }
        let mut runtime = self
            .playback_runtimes
            .entry(session_id.to_string())
            .or_default();
        update(&mut runtime);
    }

    pub(crate) fn cache_playback_runtime(
        &self,
        session_id: &str,
        snapshot: PlaybackRuntimeSnapshot,
    ) {
        self.update_playback_session(session_id, |runtime| {
            runtime.activate(snapshot, Instant::now());
        });
    }

    pub(crate) fn finish_playback_runtime(
        &self,
        session_id: &str,
        item_id: i64,
        play_session_id: Option<String>,
    ) {
        self.update_playback_session(session_id, |runtime| {
            runtime.finish(item_id, play_session_id, Instant::now());
        });
    }

    /// Returns `true` when any FFmpeg transcode task or non-stale tracked
    /// playback session is currently active in memory.
    pub fn has_active_playback(&self) -> bool {
        self.has_active_playback_at(Instant::now())
    }

    pub(super) fn has_active_playback_at(&self, now: Instant) -> bool {
        !self.transcode_manager.active_tasks.is_empty()
            || self.playback_runtimes.iter().any(|entry| {
                let runtime = entry.value();
                runtime.active.is_some()
                    && now.saturating_duration_since(runtime.cached_at)
                        < PLAYBACK_ACTIVE_RUNTIME_TTL
            })
    }
}
