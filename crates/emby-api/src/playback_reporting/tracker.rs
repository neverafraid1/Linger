//! Active playback tracker state machine and background persistence worker.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use emby_core::error::AppResult;
use emby_core::playback_reporting::{
    PLAYBACK_REPORTING_SETTING_KEY, PlaybackReportingConfig, PlaybackReportingEvent,
    PlaybackReportingQueue,
};
use emby_db::PgPool;
use emby_db::repo::playback_reporting::{
    ActivityDurationUpdate, LibraryAssetStats, NewPlaybackActivity, format_emby_item_name,
    uuid_to_raw,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, RwLock, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

/// Sessions with no playback heartbeat (`Progress` / `Ping`) for longer than
/// this threshold are finalized at their `last_seen_at` timestamp.
pub const STALE_PLAYBACK_TIMEOUT_SECS: i64 = 120;

/// Minimum interval between periodic DB progress updates for an active stream.
pub const PERIODIC_FLUSH_INTERVAL_SECS: i64 = 30;

/// Retention window for recently stopped playback tombstones so delayed
/// `Progress` heartbeats arriving right after `Stop` cannot lazily resurrect
/// a completed session.
const STOPPED_TOMBSTONE_TTL_SECS: i64 = 30;

const STALE_SWEEP_INTERVAL: Duration = Duration::from_secs(30);
const LIBRARY_ASSETS_CACHE_TTL: Duration = Duration::from_secs(60);

/// Shared runtime configuration and serialized settings persistence handle.
pub struct PlaybackReportingState {
    config: RwLock<PlaybackReportingConfig>,
    settings_lock: AsyncMutex<()>,
    library_assets_cache: RwLock<Option<(Instant, LibraryAssetStats)>>,
}

impl Default for PlaybackReportingState {
    fn default() -> Self {
        Self::new(PlaybackReportingConfig::default())
    }
}

impl PlaybackReportingState {
    pub fn new(config: PlaybackReportingConfig) -> Self {
        Self {
            config: RwLock::new(config.sanitized()),
            settings_lock: AsyncMutex::new(()),
            library_assets_cache: RwLock::new(None),
        }
    }

    pub async fn load_from_db(&self, pool: &PgPool) -> AppResult<PlaybackReportingConfig> {
        let cfg = match emby_db::repo::settings::get(pool, PLAYBACK_REPORTING_SETTING_KEY).await? {
            Some(raw) => PlaybackReportingConfig::from_json_str(&raw),
            None => PlaybackReportingConfig::default(),
        };
        *self.config.write().await = cfg.clone();
        Ok(cfg)
    }

    pub async fn get_config(&self) -> PlaybackReportingConfig {
        self.config.read().await.clone()
    }

    /// Returns cached global library asset stats (60s TTL) so filter changes
    /// on the dashboard do not re-run 4 full-library aggregate queries.
    pub async fn get_or_query_library_assets(&self, pool: &PgPool) -> AppResult<LibraryAssetStats> {
        {
            let guard = self.library_assets_cache.read().await;
            if let Some((cached_at, stats)) = guard.as_ref()
                && cached_at.elapsed() < LIBRARY_ASSETS_CACHE_TTL
            {
                return Ok(stats.clone());
            }
        }
        let fresh = emby_db::repo::playback_reporting::query_library_asset_stats(pool).await?;
        *self.library_assets_cache.write().await = Some((Instant::now(), fresh.clone()));
        Ok(fresh)
    }

    pub async fn invalidate_library_assets_cache(&self) {
        *self.library_assets_cache.write().await = None;
    }

    /// Atomically persists settings and ignored user exclusions in a single
    /// PostgreSQL transaction under a write mutex so concurrent saves cannot
    /// diverge between DB and memory. Emits ordered `SetEnabled(bool)` whenever
    /// `enabled` changes so queued events follow strict FIFO semantics.
    pub async fn save_settings(
        &self,
        pool: &PgPool,
        next_config: PlaybackReportingConfig,
        ignored_user_ids: Option<&[String]>,
        queue: Option<&PlaybackReportingQueue>,
    ) -> AppResult<PlaybackReportingConfig> {
        let _guard = self.settings_lock.lock().await;
        let sanitized = next_config.sanitized();
        let json = sanitized.to_json_string().map_err(|err| {
            emby_core::error::AppError::InternalError(format!(
                "Cannot serialize playback reporting config: {err}"
            ))
        })?;

        let mut tx = pool.begin().await?;
        emby_db::repo::settings::set_tx(&mut tx, PLAYBACK_REPORTING_SETTING_KEY, &json).await?;
        if let Some(ignored) = ignored_user_ids {
            emby_db::repo::playback_reporting::replace_ignored_users_tx(&mut tx, ignored).await?;
        }
        tx.commit().await?;

        let was_enabled = {
            let mut guard = self.config.write().await;
            let prev = guard.enabled;
            *guard = sanitized.clone();
            prev
        };
        if was_enabled != sanitized.enabled
            && let Some(q) = queue
        {
            let _ = q.enqueue(PlaybackReportingEvent::SetEnabled(sanitized.enabled));
        }
        Ok(sanitized)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TrackerKey {
    session_id: String,
    user_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TombstoneKey {
    session_id: String,
    user_id: Uuid,
    logical_item_id: Uuid,
    play_session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ActivePlaybackTracker {
    pub row_id: i64,
    pub session_id: String,
    pub user_id: Uuid,
    pub logical_item_id: Uuid,
    pub item_id: Uuid,
    pub play_session_id: Option<String>,
    pub playback_method: String,
    pub started_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub last_flushed_at: DateTime<Utc>,
    pub paused_since: Option<DateTime<Utc>>,
    pub accumulated_pause: ChronoDuration,
    pub dirty: bool,
}

impl ActivePlaybackTracker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        row_id: i64,
        session_id: String,
        user_id: Uuid,
        logical_item_id: Uuid,
        item_id: Uuid,
        play_session_id: Option<String>,
        playback_method: String,
        started_at: DateTime<Utc>,
        is_paused: bool,
    ) -> Self {
        Self {
            row_id,
            session_id,
            user_id,
            logical_item_id,
            item_id,
            play_session_id,
            playback_method,
            started_at,
            last_seen_at: started_at,
            last_flushed_at: started_at,
            paused_since: is_paused.then_some(started_at),
            accumulated_pause: ChronoDuration::zero(),
            dirty: false,
        }
    }

    /// Single canonical duration calculation used for both periodic snapshots
    /// and final settlement. Computes net playback in millisecond precision
    /// first so `play_secs - pause_secs == floor((gross - paused) / 1000)` and
    /// `0 <= pause_secs <= play_secs` always holds.
    pub fn snapshot_at(&self, end: DateTime<Utc>) -> (i32, i32) {
        let effective_end = if end < self.started_at {
            self.started_at
        } else {
            end
        };
        let gross = (effective_end - self.started_at).max(ChronoDuration::zero());
        let active_pause = self
            .paused_since
            .map(|p| (effective_end - p).max(ChronoDuration::zero()))
            .unwrap_or_else(ChronoDuration::zero);
        let paused = (self.accumulated_pause + active_pause).min(gross);
        let gross_ms = gross.num_milliseconds().max(0);
        let paused_ms = paused.num_milliseconds().clamp(0, gross_ms);
        let net_ms = (gross_ms - paused_ms).max(0);
        let play_secs = (gross_ms / 1000).clamp(0, i64::from(i32::MAX)) as i32;
        let effective_secs = (net_ms / 1000).clamp(0, i64::from(play_secs)) as i32;
        let pause_secs = (play_secs - effective_secs).clamp(0, play_secs);
        (play_secs, pause_secs)
    }

    pub fn is_stale_at(&self, now: DateTime<Utc>) -> bool {
        (now - self.last_seen_at) > ChronoDuration::seconds(STALE_PLAYBACK_TIMEOUT_SECS)
    }

    /// One-way binds a late-arriving `PlaySessionId` when `Start` omitted it.
    pub fn bind_play_session_id(&mut self, play_session_id: Option<&str>) {
        if self.play_session_id.is_none()
            && let Some(ps) = play_session_id.map(str::trim).filter(|s| !s.is_empty())
        {
            self.play_session_id = Some(ps.to_string());
        }
    }

    /// Updates pause state & heartbeat timestamp. `is_paused = None` preserves
    /// the current pause state (standard Emby `TimeUpdate` heartbeats often
    /// omit `IsPaused`). Returns `true` if pause state or playback method
    /// changed (triggering an immediate DB flush).
    pub fn apply_heartbeat(
        &mut self,
        occurred_at: DateTime<Utc>,
        is_paused: Option<bool>,
        play_method: Option<&str>,
    ) -> bool {
        let ts = if occurred_at < self.last_seen_at {
            self.last_seen_at
        } else {
            occurred_at
        };
        self.last_seen_at = ts;
        self.dirty = true;

        let mut significant_change = false;
        if let Some(paused) = is_paused {
            match (self.paused_since, paused) {
                (None, true) => {
                    self.paused_since = Some(ts);
                    significant_change = true;
                }
                (Some(since), false) => {
                    self.accumulated_pause += (ts - since).max(ChronoDuration::zero());
                    self.paused_since = None;
                    significant_change = true;
                }
                _ => {}
            }
        }
        if let Some(method) = play_method.map(str::trim).filter(|m| !m.is_empty())
            && self.playback_method != method
        {
            self.playback_method = method.to_string();
            significant_change = true;
        }
        significant_change
    }

    pub fn matches_instance(
        &self,
        logical_item_id: Uuid,
        item_id: Option<Uuid>,
        play_session_id: Option<&str>,
    ) -> bool {
        let item_matches = self.logical_item_id == logical_item_id
            || self.item_id == logical_item_id
            || item_id.is_some_and(|phys| self.item_id == phys || self.logical_item_id == phys);
        if !item_matches {
            return false;
        }
        match (
            self.play_session_id.as_deref().filter(|s| !s.is_empty()),
            play_session_id.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(cur), Some(incoming)) => cur == incoming,
            _ => true,
        }
    }

    pub fn matches_stop(
        &self,
        logical_item_id: Option<Uuid>,
        item_id: Option<Uuid>,
        play_session_id: Option<&str>,
    ) -> bool {
        if logical_item_id.is_some() || item_id.is_some() {
            let matches_logical =
                logical_item_id.is_some_and(|id| self.logical_item_id == id || self.item_id == id);
            let matches_physical =
                item_id.is_some_and(|id| self.item_id == id || self.logical_item_id == id);
            if !matches_logical && !matches_physical {
                return false;
            }
        }
        if let (Some(cur), Some(incoming)) = (
            self.play_session_id.as_deref().filter(|s| !s.is_empty()),
            play_session_id.map(str::trim).filter(|s| !s.is_empty()),
        ) && cur != incoming
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Settlement {
    Update(i64, i32, i32, Option<String>, DateTime<Utc>),
    Delete(i64),
}

fn settle_tracker(
    tracker: &ActivePlaybackTracker,
    end: DateTime<Utc>,
    min_duration_secs: i32,
) -> Settlement {
    let (play_secs, pause_secs) = tracker.snapshot_at(end);
    let net_secs = (play_secs - pause_secs).max(0);
    if min_duration_secs > 0 && net_secs < min_duration_secs {
        Settlement::Delete(tracker.row_id)
    } else {
        Settlement::Update(
            tracker.row_id,
            play_secs,
            pause_secs,
            Some(tracker.playback_method.clone()),
            end.max(tracker.started_at),
        )
    }
}

struct WorkerState {
    enabled: bool,
    active: HashMap<TrackerKey, ActivePlaybackTracker>,
    recently_stopped: HashMap<TombstoneKey, DateTime<Utc>>,
    pending_settlements: Vec<Settlement>,
}

impl Default for WorkerState {
    fn default() -> Self {
        Self {
            enabled: true,
            active: HashMap::new(),
            recently_stopped: HashMap::new(),
            pending_settlements: Vec::new(),
        }
    }
}

impl WorkerState {
    fn prune_tombstones(&mut self, now: DateTime<Utc>) {
        let ttl = ChronoDuration::seconds(STOPPED_TOMBSTONE_TTL_SECS);
        self.recently_stopped
            .retain(|_, stopped_at| (now - *stopped_at) <= ttl);
    }

    fn is_recently_stopped(
        &self,
        session_id: &str,
        user_id: Uuid,
        logical_item_id: Uuid,
        play_session_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> bool {
        let ttl = ChronoDuration::seconds(STOPPED_TOMBSTONE_TTL_SECS);
        let key = TombstoneKey {
            session_id: session_id.to_string(),
            user_id,
            logical_item_id,
            play_session_id: play_session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        };
        if let Some(stopped_at) = self.recently_stopped.get(&key)
            && (now - *stopped_at) <= ttl
        {
            return true;
        }
        false
    }

    fn record_stopped(&mut self, tracker: &ActivePlaybackTracker, at: DateTime<Utc>) {
        if self.recently_stopped.len() >= 4096 {
            self.prune_tombstones(at);
        }
        self.recently_stopped.insert(
            TombstoneKey {
                session_id: tracker.session_id.clone(),
                user_id: tracker.user_id,
                logical_item_id: tracker.logical_item_id,
                play_session_id: tracker.play_session_id.clone(),
            },
            at,
        );
    }
}

/// Spawns the dedicated single-writer Playback Reporting background worker.
/// Deliberately does NOT hold an `AppState` clone so `queue.close()` on
/// shutdown cleanly terminates the loop without self-retention deadlocks.
pub fn start_playback_reporting_worker(
    pool: PgPool,
    pr_state: Arc<PlaybackReportingState>,
    queue: PlaybackReportingQueue,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ws = WorkerState {
            enabled: pr_state.get_config().await.enabled,
            ..WorkerState::default()
        };
        let mut sweep_interval = tokio::time::interval(STALE_SWEEP_INTERVAL);
        sweep_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume initial immediate tick.
        sweep_interval.tick().await;

        loop {
            let (batch, closed_and_empty) = queue.pop_batch(64);
            if !batch.is_empty() {
                for event in batch {
                    handle_event(&pool, &pr_state, &mut ws, event).await;
                }
                continue;
            }
            if closed_and_empty {
                break;
            }
            if *shutdown_rx.borrow() {
                queue.close();
                continue;
            }

            tokio::select! {
                _ = queue.notified() => {}
                _ = sweep_interval.tick() => {
                    let now = Utc::now();
                    let _ = flush_pending_settlements(&pool, &mut ws).await;
                    sweep_stale_and_dirty_trackers(&pool, &pr_state, &mut ws, now).await;
                    ws.prune_tombstones(now);
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        queue.close();
                    }
                }
            }
        }

        // Graceful shutdown: retry pending settlements and settle all remaining
        // active trackers at their `last_seen_at` timestamp.
        let _ = flush_pending_settlements(&pool, &mut ws).await;
        finalize_all_trackers(&pool, &pr_state, &mut ws, true).await;
        debug!("Playback reporting worker stopped cleanly");
    })
}

async fn apply_settlements(pool: &PgPool, settlements: &[Settlement]) -> AppResult<()> {
    let mut updates = Vec::new();
    let mut deletes = Vec::new();
    for s in settlements {
        match s {
            Settlement::Update(id, play, pause, method, at) => {
                updates.push(ActivityDurationUpdate {
                    id: *id,
                    play_duration_secs: *play,
                    pause_duration_secs: *pause,
                    playback_method: method.clone(),
                    updated_at: *at,
                });
            }
            Settlement::Delete(id) => deletes.push(*id),
        }
    }
    if !updates.is_empty() {
        emby_db::repo::playback_reporting::update_activity_batch(pool, &updates).await?;
    }
    if !deletes.is_empty() {
        emby_db::repo::playback_reporting::delete_activities(pool, &deletes).await?;
    }
    Ok(())
}

async fn flush_pending_settlements(pool: &PgPool, ws: &mut WorkerState) -> AppResult<()> {
    if ws.pending_settlements.is_empty() {
        return Ok(());
    }
    match apply_settlements(pool, &ws.pending_settlements).await {
        Ok(()) => {
            ws.pending_settlements.clear();
            Ok(())
        }
        Err(err) => {
            warn!(
                pending = ws.pending_settlements.len(),
                error = %err,
                "Failed to flush pending playback settlements; retaining for retry"
            );
            Err(err)
        }
    }
}

async fn sweep_stale_and_dirty_trackers(
    pool: &PgPool,
    pr_state: &PlaybackReportingState,
    ws: &mut WorkerState,
    now: DateTime<Utc>,
) {
    let stale_keys: Vec<TrackerKey> = ws
        .active
        .iter()
        .filter(|(_, t)| t.is_stale_at(now))
        .map(|(k, _)| k.clone())
        .collect();
    if !stale_keys.is_empty() {
        let min_secs = pr_state.get_config().await.effective_min_duration_secs();
        let mut settlements = Vec::with_capacity(stale_keys.len());
        for key in &stale_keys {
            if let Some(tracker) = ws.active.remove(key) {
                settlements.push(settle_tracker(&tracker, tracker.last_seen_at, min_secs));
                ws.record_stopped(&tracker, tracker.last_seen_at);
            }
        }
        if let Err(err) = apply_settlements(pool, &settlements).await {
            warn!(error = %err, "Failed to persist stale playback trackers; queuing for retry");
            ws.pending_settlements.extend(settlements);
        }
    }

    // Flush active dirty trackers whose last flush exceeds the periodic interval
    // (covers Ping-only playback as well as temporarily failed Progress flushes).
    let due_keys: Vec<TrackerKey> = ws
        .active
        .iter()
        .filter(|(_, t)| {
            t.dirty
                && (t.last_seen_at - t.last_flushed_at)
                    >= ChronoDuration::seconds(PERIODIC_FLUSH_INTERVAL_SECS)
        })
        .map(|(k, _)| k.clone())
        .collect();
    if !due_keys.is_empty() {
        let mut updates = Vec::with_capacity(due_keys.len());
        for key in &due_keys {
            if let Some(tracker) = ws.active.get(key) {
                let (play, pause) = tracker.snapshot_at(tracker.last_seen_at);
                updates.push(ActivityDurationUpdate {
                    id: tracker.row_id,
                    play_duration_secs: play,
                    pause_duration_secs: pause,
                    playback_method: Some(tracker.playback_method.clone()),
                    updated_at: tracker.last_seen_at,
                });
            }
        }
        if emby_db::repo::playback_reporting::update_activity_batch(pool, &updates)
            .await
            .is_ok()
        {
            for key in due_keys {
                if let Some(tracker) = ws.active.get_mut(&key) {
                    tracker.last_flushed_at = tracker.last_seen_at;
                    tracker.dirty = false;
                }
            }
        }
    }
}

async fn finalize_all_trackers(
    pool: &PgPool,
    pr_state: &PlaybackReportingState,
    ws: &mut WorkerState,
    on_shutdown: bool,
) {
    if ws.active.is_empty() {
        return;
    }
    let min_secs = pr_state.get_config().await.effective_min_duration_secs();
    let drained: Vec<ActivePlaybackTracker> = ws.active.drain().map(|(_, v)| v).collect();
    let settlements: Vec<Settlement> = drained
        .iter()
        .map(|t| settle_tracker(t, t.last_seen_at, min_secs))
        .collect();
    for t in &drained {
        ws.record_stopped(t, t.last_seen_at);
    }
    if let Err(err) = apply_settlements(pool, &settlements).await {
        warn!(
            error = %err,
            on_shutdown,
            "Failed to finalize active playback trackers"
        );
        if !on_shutdown {
            ws.pending_settlements.extend(settlements);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_new_tracker(
    pool: &PgPool,
    ws: &mut WorkerState,
    key: TrackerKey,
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
) {
    let ctx = match emby_db::repo::playback_reporting::get_playback_context(
        pool,
        item_id,
        key.user_id,
        &key.session_id,
    )
    .await
    {
        Ok(Some(ctx)) => ctx,
        Ok(None) => return,
        Err(err) => {
            warn!(%item_id, error = %err, "Failed to load playback context for reporting");
            return;
        }
    };

    let formatted_name = format_emby_item_name(
        &ctx.item_type,
        &ctx.item_name,
        ctx.series_name.as_deref(),
        ctx.season_number,
        ctx.episode_number,
    );
    let effective_method = play_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("DirectPlay")
        .to_string();
    let normalized_ps = play_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let entry = NewPlaybackActivity {
        started_at: occurred_at,
        updated_at: occurred_at,
        user_id: ctx.user_exists.then_some(key.user_id),
        user_id_raw: uuid_to_raw(key.user_id),
        user_name_snapshot: ctx.user_name.unwrap_or_default(),
        item_id: Some(ctx.item_id),
        item_public_id: ctx.item_public_id,
        entity_id: Some(ctx.entity_id),
        series_id: ctx.series_id,
        series_name: ctx.series_name,
        item_type: ctx.item_type,
        item_name: formatted_name,
        playback_method: effective_method.clone(),
        transcode_reasons: String::new(),
        client_name: client_name
            .filter(|s| !s.trim().is_empty())
            .or(ctx.session_client_name)
            .unwrap_or_default(),
        device_id,
        device_name: device_name
            .filter(|s| !s.trim().is_empty())
            .or(ctx.session_device_name)
            .unwrap_or_default(),
        remote_address: remote_address
            .filter(|s| !s.trim().is_empty())
            .or(ctx.session_remote_address)
            .unwrap_or_default(),
        play_duration_secs: 0,
        pause_duration_secs: 0,
    };

    match emby_db::repo::playback_reporting::insert_activity(pool, &entry).await {
        Ok(row_id) => {
            let tracker = ActivePlaybackTracker::new(
                row_id,
                key.session_id.clone(),
                key.user_id,
                logical_item_id,
                item_id,
                normalized_ps,
                effective_method,
                occurred_at,
                is_paused,
            );
            ws.active.insert(key, tracker);
        }
        Err(err) => {
            warn!(%item_id, error = %err, "Failed to insert playback activity row");
        }
    }
}

async fn settle_and_remove_one(
    pool: &PgPool,
    ws: &mut WorkerState,
    key: &TrackerKey,
    end: DateTime<Utc>,
    min_secs: i32,
) {
    let Some(tracker) = ws.active.remove(key) else {
        return;
    };
    let settlement = settle_tracker(&tracker, end, min_secs);
    ws.record_stopped(&tracker, end);
    if let Err(err) = apply_settlements(pool, std::slice::from_ref(&settlement)).await {
        warn!(error = %err, "Failed to settle playback tracker; queuing final settlement for retry");
        ws.pending_settlements.push(settlement);
    }
}

async fn flush_tracker_if_due(pool: &PgPool, ws: &mut WorkerState, key: &TrackerKey, force: bool) {
    let flush_update = ws.active.get(key).and_then(|tracker| {
        let due = (tracker.last_seen_at - tracker.last_flushed_at)
            >= ChronoDuration::seconds(PERIODIC_FLUSH_INTERVAL_SECS);
        if force || due {
            let (play, pause) = tracker.snapshot_at(tracker.last_seen_at);
            Some(ActivityDurationUpdate {
                id: tracker.row_id,
                play_duration_secs: play,
                pause_duration_secs: pause,
                playback_method: Some(tracker.playback_method.clone()),
                updated_at: tracker.last_seen_at,
            })
        } else {
            None
        }
    });
    if let Some(upd) = flush_update
        && emby_db::repo::playback_reporting::update_activity_batch(pool, &[upd])
            .await
            .is_ok()
        && let Some(tracker) = ws.active.get_mut(key)
    {
        tracker.last_flushed_at = tracker.last_seen_at;
        tracker.dirty = false;
    }
}

async fn handle_event(
    pool: &PgPool,
    pr_state: &PlaybackReportingState,
    ws: &mut WorkerState,
    event: PlaybackReportingEvent,
) {
    match event {
        PlaybackReportingEvent::SetEnabled(enabled) => {
            ws.enabled = enabled;
            if !enabled {
                finalize_all_trackers(pool, pr_state, ws, false).await;
            }
        }
        PlaybackReportingEvent::Flush(reply) => {
            if let Err(err) = flush_pending_settlements(pool, ws).await {
                let _ = reply.send(Err(err));
                return;
            }
            // Persist current snapshots of all active trackers WITHOUT closing
            // them (so ongoing plays continue cleanly after a flush).
            let mut updates = Vec::new();
            for tracker in ws.active.values() {
                let (play, pause) = tracker.snapshot_at(tracker.last_seen_at);
                updates.push(ActivityDurationUpdate {
                    id: tracker.row_id,
                    play_duration_secs: play,
                    pause_duration_secs: pause,
                    playback_method: Some(tracker.playback_method.clone()),
                    updated_at: tracker.last_seen_at,
                });
            }
            let res =
                emby_db::repo::playback_reporting::update_activity_batch(pool, &updates).await;
            if res.is_ok() {
                for tracker in ws.active.values_mut() {
                    tracker.last_flushed_at = tracker.last_seen_at;
                    tracker.dirty = false;
                }
            }
            let _ = reply.send(res);
        }
        PlaybackReportingEvent::Ping {
            session_id,
            play_session_id,
            occurred_at,
        } => {
            let ps = play_session_id.trim();
            if ps.is_empty() || !ws.enabled {
                return;
            }
            let matching_key = ws
                .active
                .iter()
                .find(|(_, t)| {
                    t.session_id == session_id && t.play_session_id.as_deref() == Some(ps)
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = matching_key {
                let stale = ws
                    .active
                    .get(&key)
                    .is_some_and(|t| t.is_stale_at(occurred_at));
                if stale {
                    let end = ws
                        .active
                        .get(&key)
                        .map(|t| t.last_seen_at)
                        .unwrap_or(occurred_at);
                    let min_secs = pr_state.get_config().await.effective_min_duration_secs();
                    settle_and_remove_one(pool, ws, &key, end, min_secs).await;
                } else if let Some(tracker) = ws.active.get_mut(&key) {
                    let _ = tracker.apply_heartbeat(occurred_at, None, None);
                    flush_tracker_if_due(pool, ws, &key, false).await;
                }
            }
        }
        PlaybackReportingEvent::Start {
            session_id,
            user_id,
            logical_item_id,
            item_id,
            play_session_id,
            play_method,
            is_paused,
            client_name,
            device_id,
            device_name,
            remote_address,
            occurred_at,
        } => {
            if !ws.enabled || user_id.is_nil() {
                return;
            }
            let key = TrackerKey {
                session_id,
                user_id,
            };
            let min_secs = pr_state.get_config().await.effective_min_duration_secs();

            // Check any existing tracker on this `(session_id, user_id)`.
            if let Some(existing) = ws.active.get(&key) {
                let is_stale = existing.is_stale_at(occurred_at);
                let same_instance = !is_stale
                    && existing.matches_instance(
                        logical_item_id,
                        Some(item_id),
                        play_session_id.as_deref(),
                    );
                if same_instance {
                    // Idempotent duplicate Start for the same playback instance:
                    // preserve original `started_at` & `row_id`.
                    let mut changed = false;
                    if let Some(tracker) = ws.active.get_mut(&key) {
                        tracker.bind_play_session_id(play_session_id.as_deref());
                        changed = tracker.apply_heartbeat(
                            occurred_at,
                            Some(is_paused),
                            play_method.as_deref(),
                        );
                    }
                    if changed {
                        flush_tracker_if_due(pool, ws, &key, true).await;
                    }
                    return;
                }
                // Stale, switched item, or explicit new `play_session_id`:
                // settle the previous tracker at its `last_seen_at` first.
                let end = existing.last_seen_at;
                settle_and_remove_one(pool, ws, &key, end, min_secs).await;
            }

            start_new_tracker(
                pool,
                ws,
                key,
                logical_item_id,
                item_id,
                play_session_id,
                play_method,
                is_paused,
                client_name,
                device_id,
                device_name,
                remote_address,
                occurred_at,
            )
            .await;
        }
        PlaybackReportingEvent::Progress {
            session_id,
            user_id,
            logical_item_id,
            item_id,
            play_session_id,
            play_method,
            is_paused,
            client_name,
            device_id,
            device_name,
            remote_address,
            occurred_at,
        } => {
            if !ws.enabled || user_id.is_nil() {
                return;
            }
            let key = TrackerKey {
                session_id: session_id.clone(),
                user_id,
            };
            let min_secs = pr_state.get_config().await.effective_min_duration_secs();

            // Synchronously settle stale tracker BEFORE processing the incoming
            // heartbeat so a disconnect gap > 120s is never counted as watched.
            if let Some(existing) = ws.active.get(&key)
                && existing.is_stale_at(occurred_at)
            {
                let end = existing.last_seen_at;
                settle_and_remove_one(pool, ws, &key, end, min_secs).await;
            }

            let effective_logical = logical_item_id.or(item_id);
            if let Some(existing) = ws.active.get(&key) {
                let matches = match effective_logical {
                    Some(wanted) => {
                        existing.matches_instance(wanted, item_id, play_session_id.as_deref())
                    }
                    None => existing.matches_stop(None, None, play_session_id.as_deref()),
                };
                if matches {
                    let mut significant = false;
                    if let Some(tracker) = ws.active.get_mut(&key) {
                        tracker.bind_play_session_id(play_session_id.as_deref());
                        significant =
                            tracker.apply_heartbeat(occurred_at, is_paused, play_method.as_deref());
                    }
                    flush_tracker_if_due(pool, ws, &key, significant).await;
                    return;
                }
                // Support Progress-only clients switching to a new item/play_session
                // without sending Stop/Start: only switch forward in time when
                // the incoming instance carries a new non-empty PlaySessionId
                // and is not in the recent stopped tombstone table.
                let incoming_ps = play_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let is_distinct_ps =
                    incoming_ps.is_some_and(|ps| existing.play_session_id.as_deref() != Some(ps));
                let can_switch = is_distinct_ps
                    && occurred_at >= existing.last_seen_at
                    && effective_logical.is_some()
                    && item_id.is_some()
                    && !ws.is_recently_stopped(
                        &session_id,
                        user_id,
                        effective_logical.unwrap(),
                        incoming_ps,
                        occurred_at,
                    );
                if !can_switch {
                    // Delayed progress for a different / previously stopped item; ignore.
                    return;
                }
                let end = existing.last_seen_at;
                settle_and_remove_one(pool, ws, &key, end, min_secs).await;
            }

            // Lazy-start on Progress only if we know the item AND this exact
            // instance was NOT stopped within the recent tombstone window.
            let (Some(logical_id), Some(phys_id)) = (effective_logical, item_id) else {
                return;
            };
            if ws.is_recently_stopped(
                &session_id,
                user_id,
                logical_id,
                play_session_id.as_deref(),
                occurred_at,
            ) {
                return;
            }
            start_new_tracker(
                pool,
                ws,
                key,
                logical_id,
                phys_id,
                play_session_id,
                play_method,
                is_paused.unwrap_or(false),
                client_name,
                device_id,
                device_name,
                remote_address,
                occurred_at,
            )
            .await;
        }
        PlaybackReportingEvent::Stop {
            session_id,
            user_id,
            logical_item_id,
            item_id,
            play_session_id,
            occurred_at,
        } => {
            if user_id.is_nil() {
                return;
            }
            let key = TrackerKey {
                session_id,
                user_id,
            };
            let min_secs = pr_state.get_config().await.effective_min_duration_secs();
            let Some(existing) = ws.active.get(&key) else {
                return;
            };
            if !existing.matches_stop(logical_item_id, item_id, play_session_id.as_deref()) {
                // Delayed Stop for an older item must never terminate the new
                // active playback on this session.
                return;
            }
            let end = if existing.is_stale_at(occurred_at) {
                existing.last_seen_at
            } else {
                occurred_at.max(existing.last_seen_at)
            };
            settle_and_remove_one(pool, ws, &key, end, min_secs).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn pause_and_stop_settlement_never_counts_paused_time() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let uid = Uuid::new_v4();
        let item = Uuid::new_v4();
        let mut tracker = ActivePlaybackTracker::new(
            42,
            "s1".into(),
            uid,
            item,
            item,
            Some("ps1".into()),
            "DirectPlay".into(),
            t0,
            false,
        );

        // Play 10s, pause at t+10s, remain paused for 300s, stop directly while paused.
        assert!(tracker.apply_heartbeat(t0 + ChronoDuration::seconds(10), Some(true), None));
        let stop_at = t0 + ChronoDuration::seconds(310);
        let (play, pause) = tracker.snapshot_at(stop_at);
        assert_eq!(play, 310);
        assert_eq!(pause, 300);

        // With 15s threshold: net=10s -> deleted; with filter disabled (0s): kept.
        assert_eq!(
            settle_tracker(&tracker, stop_at, 15),
            Settlement::Delete(42)
        );
        assert!(matches!(
            settle_tracker(&tracker, stop_at, 0),
            Settlement::Update(42, 310, 300, _, _)
        ));
    }

    #[test]
    fn none_is_paused_preserves_current_state_and_short_play_boundaries() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let item = Uuid::new_v4();
        let mut tracker = ActivePlaybackTracker::new(
            7,
            "s1".into(),
            Uuid::new_v4(),
            item,
            item,
            None,
            "DirectPlay".into(),
            t0,
            true, // started already paused!
        );

        // Heartbeat with is_paused=None must NOT unpause.
        assert!(!tracker.apply_heartbeat(t0 + ChronoDuration::seconds(20), None, None));
        assert_eq!(
            tracker.snapshot_at(t0 + ChronoDuration::seconds(20)),
            (20, 20)
        );

        // Unpause at t+20s, then check 14s / 15s / 16s net durations.
        assert!(tracker.apply_heartbeat(t0 + ChronoDuration::seconds(20), Some(false), None));
        assert_eq!(
            settle_tracker(&tracker, t0 + ChronoDuration::seconds(34), 15),
            Settlement::Delete(7)
        );
        assert!(matches!(
            settle_tracker(&tracker, t0 + ChronoDuration::seconds(35), 15),
            Settlement::Update(7, 35, 20, _, _)
        ));
        assert!(matches!(
            settle_tracker(&tracker, t0 + ChronoDuration::seconds(36), 15),
            Settlement::Update(7, 36, 20, _, _)
        ));
    }

    #[test]
    fn subsecond_net_duration_prevents_rounding_past_short_play_threshold() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let item = Uuid::new_v4();
        let mut tracker = ActivePlaybackTracker::new(
            8,
            "s1".into(),
            Uuid::new_v4(),
            item,
            item,
            Some("ps-sub".into()),
            "DirectPlay".into(),
            t0,
            false,
        );
        // Gross 15.2s, paused 0.8s -> net 14.4s -> effective 14s (< 15s threshold).
        tracker.apply_heartbeat(t0 + ChronoDuration::milliseconds(5_000), Some(true), None);
        tracker.apply_heartbeat(t0 + ChronoDuration::milliseconds(5_800), Some(false), None);
        let stop_at = t0 + ChronoDuration::milliseconds(15_200);
        let (play, pause) = tracker.snapshot_at(stop_at);
        assert_eq!(play - pause, 14);
        assert_eq!(settle_tracker(&tracker, stop_at, 15), Settlement::Delete(8));
    }

    #[test]
    fn continuous_time_updates_never_stale_and_gap_over_120s_triggers_stale() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let item = Uuid::new_v4();
        let mut tracker = ActivePlaybackTracker::new(
            9,
            "s1".into(),
            Uuid::new_v4(),
            item,
            item,
            Some("ps1".into()),
            "DirectPlay".into(),
            t0,
            false,
        );
        // Plain heartbeats every 30s for 5 minutes -> never stale.
        for step in 1..=10 {
            let at = t0 + ChronoDuration::seconds(step * 30);
            assert!(!tracker.is_stale_at(at));
            tracker.apply_heartbeat(at, None, None);
        }
        assert_eq!(
            tracker.snapshot_at(t0 + ChronoDuration::seconds(300)),
            (300, 0)
        );

        // Gap of 125s -> stale; must settle at last_seen_at (300s), NOT 425s!
        let late = t0 + ChronoDuration::seconds(425);
        assert!(tracker.is_stale_at(late));
        assert_eq!(tracker.snapshot_at(tracker.last_seen_at), (300, 0));
    }

    #[test]
    fn instance_matching_isolates_delayed_stop_and_multiversion_and_late_ps_binding() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let uid = Uuid::new_v4();
        let item_a = Uuid::new_v4();
        let item_b = Uuid::new_v4();
        let item_b_v2 = Uuid::new_v4();
        let mut tracker_b = ActivePlaybackTracker::new(
            2,
            "s1".into(),
            uid,
            item_b,
            item_b,
            None,
            "DirectPlay".into(),
            t0,
            false,
        );
        // Multi-version: logical ItemId=item_b with physical version item_b_v2 matches!
        assert!(tracker_b.matches_instance(item_b, Some(item_b_v2), Some("ps-b")));
        // One-way PlaySessionId binding: None -> Some("ps-b"), subsequent ps-other ignored.
        tracker_b.bind_play_session_id(Some("ps-b"));
        assert_eq!(tracker_b.play_session_id.as_deref(), Some("ps-b"));
        tracker_b.bind_play_session_id(Some("ps-other"));
        assert_eq!(tracker_b.play_session_id.as_deref(), Some("ps-b"));

        assert!(!tracker_b.matches_stop(Some(item_a), Some(item_a), Some("ps-a")));
        assert!(!tracker_b.matches_stop(Some(item_b), Some(item_b), Some("ps-a")));
        assert!(tracker_b.matches_stop(Some(item_b), Some(item_b_v2), Some("ps-b")));
        assert!(tracker_b.matches_stop(None, None, None));

        // Same item with a new distinct play_session_id is a separate instance.
        assert!(!tracker_b.matches_instance(item_b, Some(item_b), Some("ps-b-rewatch")));

        let mut ws = WorkerState::default();
        ws.record_stopped(&tracker_b, t0);
        assert!(ws.is_recently_stopped(
            "s1",
            uid,
            item_b,
            Some("ps-b"),
            t0 + ChronoDuration::seconds(5)
        ));
        assert!(!ws.is_recently_stopped(
            "s1",
            uid,
            item_b,
            Some("ps-b"),
            t0 + ChronoDuration::seconds(40)
        ));
    }
}
