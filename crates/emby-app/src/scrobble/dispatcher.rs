//! Shared `ScrobbleState` and real-time asynchronous event dispatcher.
//!
//! Coordinates per-(user, provider) FIFO queues with session-scoped pause
//! coalescing, adjacent batch coalescing for manual history/favorites,
//! queue-full critical event protection, and best-effort shutdown draining.

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use emby_core::{
    concurrency::InflightClaimSet,
    error::AppResult,
    scrobble::{ScrobbleEvent, ScrobblePlaybackKind},
    state::AppState,
};
use emby_db::models::UserScrobbleAccountRow;
use emby_db::repo::scrobble::ScrobbleMediaTarget;
pub use emby_dto::admin::ScrobbleLogEntry;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::scrobble::client::{ScrobbleClient, ScrobbleClientError, ScrobbleRequestContext};
use crate::scrobble::provider::{
    ExternalMediaIds, ScrobbleProvider, ScrobbleRuntimeOverrides, extract_episode_own_ids,
    resolve_episode_range_end, resolve_episode_series_ids,
};

const MAX_LOG_ENTRIES_PER_ACCOUNT: usize = 50;
const MAX_QUEUE_PER_ACCOUNT: usize = 64;
const MAX_CONCURRENT_ACCOUNTS: usize = 4;
const REALTIME_RATE_WAIT_BUDGET: Duration = Duration::from_secs(30);
const SHUTDOWN_RATE_WAIT_BUDGET: Duration = Duration::from_secs(2);
const SYNC_BATCH_CHUNK_SIZE: usize = 100;
const MAX_PENDING_LIBRARY_SYNC_ITEMS: usize = 50_000;
pub const PROGRESS_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeHistoryEntry {
    pub show_ids: ExternalMediaIds,
    pub season: i32,
    pub number: i32,
    pub episode_ids: Option<ExternalMediaIds>,
    pub watched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAccountPolicy {
    pub user_id: Uuid,
    pub provider: ScrobbleProvider,
    pub binding_version: i64,
    pub scrobble_enabled: bool,
    pub sync_manual_playstate: bool,
    pub sync_favorites: bool,
    pub excluded_library_ids: HashSet<i64>,
}

impl CachedAccountPolicy {
    fn request_context<'a>(
        &self,
        state: &'a AppState,
        rate_wait_budget: Duration,
    ) -> ScrobbleRequestContext<'a> {
        ScrobbleRequestContext {
            state,
            user_id: self.user_id,
            provider: self.provider,
            expected_binding_version: self.binding_version,
            rate_wait_budget,
        }
    }

    fn from_row(row: &UserScrobbleAccountRow) -> Option<Self> {
        let provider = ScrobbleProvider::parse(&row.provider)?;
        Some(Self {
            user_id: row.user_id,
            provider,
            binding_version: row.binding_version,
            scrobble_enabled: row.scrobble_enabled,
            sync_manual_playstate: row.sync_manual_playstate,
            sync_favorites: row.sync_favorites,
            excluded_library_ids: row.excluded_library_ids.iter().copied().collect(),
        })
    }
}

#[derive(Default)]
struct CachedAccountsSnapshot {
    /// Per-(user_id, provider) policy generation so reloading/editing User A
    /// NEVER drops queued events belonging to User B or another provider.
    account_generations: HashMap<AccountKey, u64>,
    by_user: HashMap<Uuid, Vec<CachedAccountPolicy>>,
}

/// Process-wide singleton shared across HTTP routes (`ApiState`), the real-time
/// `ScrobbleDispatcher`, and scheduled tasks (`scanner_service.rs`).
pub struct ScrobbleState {
    pub client: ScrobbleClient,
    accounts: RwLock<CachedAccountsSnapshot>,
    logs: DashMap<(Uuid, ScrobbleProvider), StdMutex<VecDeque<ScrobbleLogEntry>>>,
    progress_backoff_until: DashMap<AccountKey, Instant>,
    pub sync_inflight: InflightClaimSet<(Uuid, ScrobbleProvider)>,
}

impl Default for ScrobbleState {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrobbleState {
    pub fn new() -> Self {
        Self::new_with_overrides(ScrobbleRuntimeOverrides::default())
    }

    /// Test-only constructor allowing integration tests to inject mock server
    /// base URLs and custom pacing without exposing any runtime override route.
    pub fn new_with_overrides(overrides: ScrobbleRuntimeOverrides) -> Self {
        Self {
            client: ScrobbleClient::new(overrides),
            accounts: RwLock::new(CachedAccountsSnapshot::default()),
            logs: DashMap::new(),
            progress_backoff_until: DashMap::new(),
            sync_inflight: InflightClaimSet::new(),
        }
    }

    pub fn is_progress_backed_off(&self, key: AccountKey) -> bool {
        self.is_progress_backed_off_at(key, Instant::now())
    }

    pub fn is_progress_backed_off_at(&self, key: AccountKey, now: Instant) -> bool {
        let Some(entry) = self.progress_backoff_until.get(&key) else {
            return false;
        };
        let until = *entry.value();
        drop(entry);
        if until > now {
            true
        } else {
            self.progress_backoff_until
                .remove_if(&key, |_, ts| *ts == until);
            false
        }
    }

    pub fn backoff_progress(&self, key: AccountKey, duration: Duration) {
        self.backoff_progress_at(key, Instant::now(), duration);
    }

    pub fn backoff_progress_at(&self, key: AccountKey, now: Instant, duration: Duration) {
        let until = now + duration.max(PROGRESS_RATE_LIMIT_BACKOFF);
        self.progress_backoff_until
            .entry(key)
            .and_modify(|existing| {
                if until > *existing {
                    *existing = until;
                }
            })
            .or_insert(until);
    }

    /// Reloads active scrobble bindings from PostgreSQL, bumping the generation
    /// ONLY for accounts whose policy changed, were added, or were removed.
    pub async fn reload(&self, app_state: &AppState) -> AppResult<()> {
        let rows = emby_db::repo::scrobble::list_enabled_active(&app_state.db).await?;
        let mut by_user: HashMap<Uuid, Vec<CachedAccountPolicy>> = HashMap::new();
        let mut next_by_key: HashMap<AccountKey, CachedAccountPolicy> = HashMap::new();
        for row in &rows {
            if let Some(policy) = CachedAccountPolicy::from_row(row) {
                next_by_key.insert((policy.user_id, policy.provider), policy.clone());
                by_user.entry(policy.user_id).or_default().push(policy);
            }
        }
        let active_user_ids: Vec<Uuid> = by_user.keys().copied().collect();
        {
            let mut guard = self.accounts.write().await;
            let mut old_by_key: HashMap<AccountKey, CachedAccountPolicy> = HashMap::new();
            for list in guard.by_user.values() {
                for p in list {
                    old_by_key.insert((p.user_id, p.provider), p.clone());
                }
            }
            for (key, old_policy) in &old_by_key {
                if next_by_key.get(key) != Some(old_policy) {
                    let generation = guard.account_generations.entry(*key).or_insert(0);
                    *generation = generation.wrapping_add(1);
                }
            }
            for key in next_by_key.keys() {
                if !old_by_key.contains_key(key) {
                    let generation = guard.account_generations.entry(*key).or_insert(0);
                    *generation = generation.wrapping_add(1);
                }
            }
            guard.by_user = by_user;
        }
        app_state.sync_scrobble_active_users(active_user_ids);
        Ok(())
    }

    /// Immediately evicts one `(user_id, provider)` policy from memory (e.g.
    /// after `invalid_grant` auto-disables that account) without affecting any
    /// other provider or user.
    pub async fn evict_account(
        &self,
        user_id: Uuid,
        provider: ScrobbleProvider,
        expected_binding_version: i64,
    ) {
        let mut guard = self.accounts.write().await;
        let Some(list) = guard.by_user.get_mut(&user_id) else {
            return;
        };
        let Some(index) = list
            .iter()
            .position(|p| p.provider == provider && p.binding_version == expected_binding_version)
        else {
            return;
        };
        list.remove(index);
        if list.is_empty() {
            guard.by_user.remove(&user_id);
        }
        let generation = guard
            .account_generations
            .entry((user_id, provider))
            .or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    pub async fn current_account_generation(&self, key: AccountKey) -> Option<u64> {
        let guard = self.accounts.read().await;
        let is_active = guard
            .by_user
            .get(&key.0)
            .is_some_and(|list| list.iter().any(|p| p.provider == key.1));
        if !is_active {
            return None;
        }
        Some(guard.account_generations.get(&key).copied().unwrap_or(0))
    }

    pub async fn user_policies(&self, user_id: Uuid) -> Vec<(u64, CachedAccountPolicy)> {
        let guard = self.accounts.read().await;
        guard
            .by_user
            .get(&user_id)
            .map(|list| {
                list.iter()
                    .map(|policy| {
                        let generation = guard
                            .account_generations
                            .get(&(policy.user_id, policy.provider))
                            .copied()
                            .unwrap_or(0);
                        (generation, policy.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn push_log(
        &self,
        user_id: Uuid,
        provider: ScrobbleProvider,
        action: impl Into<String>,
        success: bool,
        detail: impl Into<String>,
    ) {
        let entry = ScrobbleLogEntry {
            timestamp: Utc::now(),
            provider: provider.as_str().to_string(),
            action: action.into(),
            success,
            detail: detail.into(),
        };
        let queue_lock = self
            .logs
            .entry((user_id, provider))
            .or_insert_with(|| StdMutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES_PER_ACCOUNT)));
        let mut guard = queue_lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_LOG_ENTRIES_PER_ACCOUNT {
            guard.pop_back();
        }
        guard.push_front(entry);
    }

    pub fn get_logs(&self, user_id: Uuid, provider: ScrobbleProvider) -> Vec<ScrobbleLogEntry> {
        let Some(entry) = self.logs.get(&(user_id, provider)) else {
            return Vec::new();
        };
        let guard = entry.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn clear_logs(&self, user_id: Uuid, provider: ScrobbleProvider) {
        self.logs.remove(&(user_id, provider));
    }

    pub fn cleanup_user(&self, user_id: Uuid) {
        self.client.clear_user_memory(user_id);
        for provider in ScrobbleProvider::ALL {
            self.logs.remove(&(user_id, provider));
            self.progress_backoff_until.remove(&(user_id, provider));
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedWork {
    generation: u64,
    policy: CachedAccountPolicy,
    event: ScrobbleEvent,
}

impl QueuedWork {
    fn is_coalescible_progress(&self) -> bool {
        matches!(
            self.event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Progress,
                ..
            }
        )
    }

    fn is_coalescible_pause_unpause(&self) -> bool {
        matches!(
            self.event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Pause | ScrobblePlaybackKind::Unpause,
                ..
            }
        )
    }

    fn is_coalescible_transient_playback(&self) -> bool {
        self.is_coalescible_progress() || self.is_coalescible_pause_unpause()
    }

    fn is_non_critical_start(&self) -> bool {
        matches!(
            self.event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Start,
                ..
            }
        )
    }

    fn playback_session_key(&self) -> Option<(i64, &str, Option<&str>)> {
        match &self.event {
            ScrobbleEvent::Playback {
                item_id,
                session_id,
                play_session_id,
                ..
            } => Some((*item_id, session_id.as_str(), play_session_id.as_deref())),
            _ => None,
        }
    }
}

type AccountKey = (Uuid, ScrobbleProvider);

/// Spawns the background real-time scrobble dispatcher.
pub fn start_scrobble_dispatcher(
    app_state: AppState,
    scrobble_state: Arc<ScrobbleState>,
    mut rx: mpsc::Receiver<ScrobbleEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let debounce_duration = scrobble_state.client.library_sync_debounce();
        let mut queues: HashMap<AccountKey, VecDeque<QueuedWork>> = HashMap::new();
        let mut in_flight_accounts: HashSet<AccountKey> = HashSet::new();
        let mut in_flight_tasks: HashMap<tokio::task::Id, AccountKey> = HashMap::new();
        let mut active_tasks: JoinSet<AccountKey> = JoinSet::new();
        let mut pending_library_items: HashSet<i64> = HashSet::new();
        let mut library_sync_deadline: Option<tokio::time::Instant> = None;
        let mut library_sync_tasks: JoinSet<()> = JoinSet::new();
        let mut shutting_down = false;

        loop {
            spawn_ready_account_tasks(
                &app_state,
                &scrobble_state,
                &mut queues,
                &mut in_flight_accounts,
                &mut in_flight_tasks,
                &mut active_tasks,
                shutting_down,
            );

            if shutting_down
                && active_tasks.is_empty()
                && queues.is_empty()
                && library_sync_tasks.is_empty()
            {
                info!("Scrobble dispatcher drained cleanly on shutdown");
                break;
            }

            if shutting_down {
                pending_library_items.clear();
                library_sync_deadline = None;
                if !active_tasks.is_empty() {
                    if let Some(joined) = active_tasks.join_next_with_id().await {
                        reap_delivery_task(
                            joined,
                            &mut in_flight_tasks,
                            &mut in_flight_accounts,
                            true,
                        );
                    }
                } else if let Some(Err(error)) = library_sync_tasks.join_next().await {
                    warn!(%error, "Scrobble library-scan sync task failed during shutdown");
                }
                continue;
            }

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        shutting_down = true;
                        pending_library_items.clear();
                        library_sync_deadline = None;
                        while let Ok(event) = rx.try_recv() {
                            if !matches!(event, ScrobbleEvent::LibraryItemsIdentified { .. }) {
                                enqueue_event(&scrobble_state, &mut queues, event).await;
                            }
                        }
                        let remaining: usize = queues.values().map(VecDeque::len).sum();
                        if remaining > 0 {
                            info!(remaining, "Scrobble dispatcher entering best-effort shutdown drain");
                        }
                    }
                }
                maybe_event = rx.recv() => {
                    match maybe_event {
                        Some(ScrobbleEvent::LibraryItemsIdentified { item_ids, .. }) => {
                            record_library_items_for_debounce(
                                &mut pending_library_items,
                                &mut library_sync_deadline,
                                item_ids,
                                debounce_duration,
                            );
                        }
                        Some(event) => {
                            enqueue_event(&scrobble_state, &mut queues, event).await;
                        }
                        None => {
                            shutting_down = true;
                        }
                    }
                }
                _ = wait_for_optional_deadline(library_sync_deadline), if library_sync_deadline.is_some() => {
                    library_sync_deadline = None;
                    if !pending_library_items.is_empty() {
                        let item_ids: Vec<i64> = pending_library_items.drain().collect();
                        let state_clone = app_state.clone();
                        let scrobble_clone = Arc::clone(&scrobble_state);
                        let mut task_shutdown_rx = shutdown_rx.clone();
                        library_sync_tasks.spawn(async move {
                            if let Err(error) = crate::scrobble::sync::import_newly_identified_items(
                                &state_clone,
                                &scrobble_clone,
                                item_ids,
                                &mut task_shutdown_rx,
                            )
                            .await
                            {
                                debug!(%error, "Post-scrape scrobble sync skipped or failed");
                            }
                        });
                    }
                }
                Some(joined) = active_tasks.join_next_with_id(), if !active_tasks.is_empty() => {
                    reap_delivery_task(
                        joined,
                        &mut in_flight_tasks,
                        &mut in_flight_accounts,
                        false,
                    );
                }
                Some(joined) = library_sync_tasks.join_next(), if !library_sync_tasks.is_empty() => {
                    if let Err(error) = joined {
                        warn!(%error, "Scrobble library-scan sync worker task failed");
                    }
                }
            }
        }
    })
}

async fn wait_for_optional_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(target) => tokio::time::sleep_until(target).await,
        None => std::future::pending::<()>().await,
    }
}

fn record_library_items_for_debounce(
    pending: &mut HashSet<i64>,
    deadline: &mut Option<tokio::time::Instant>,
    item_ids: Vec<i64>,
    debounce_duration: Duration,
) {
    if item_ids.is_empty() {
        return;
    }
    for id in item_ids {
        if pending.len() >= MAX_PENDING_LIBRARY_SYNC_ITEMS {
            break;
        }
        pending.insert(id);
    }
    if pending.is_empty() {
        return;
    }
    let next = tokio::time::Instant::now() + debounce_duration;
    if pending.len() >= MAX_PENDING_LIBRARY_SYNC_ITEMS {
        deadline.get_or_insert(next);
    } else {
        *deadline = Some(next);
    }
}

fn spawn_ready_account_tasks(
    app_state: &AppState,
    scrobble_state: &Arc<ScrobbleState>,
    queues: &mut HashMap<AccountKey, VecDeque<QueuedWork>>,
    in_flight_accounts: &mut HashSet<AccountKey>,
    in_flight_tasks: &mut HashMap<tokio::task::Id, AccountKey>,
    active_tasks: &mut JoinSet<AccountKey>,
    shutting_down: bool,
) {
    while active_tasks.len() < MAX_CONCURRENT_ACCOUNTS {
        let Some(next_key) = pick_next_ready_account(queues, in_flight_accounts, shutting_down)
        else {
            break;
        };
        let Some(batch) = pop_next_batch(queues, next_key, shutting_down) else {
            queues.remove(&next_key);
            continue;
        };
        if queues.get(&next_key).is_some_and(VecDeque::is_empty) {
            queues.remove(&next_key);
        }
        in_flight_accounts.insert(next_key);
        let state_clone = app_state.clone();
        let scrobble_clone = Arc::clone(scrobble_state);
        let rate_budget = if shutting_down {
            SHUTDOWN_RATE_WAIT_BUDGET
        } else {
            REALTIME_RATE_WAIT_BUDGET
        };
        let handle = active_tasks.spawn(async move {
            deliver_batch(&state_clone, &scrobble_clone, next_key, batch, rate_budget).await;
            next_key
        });
        in_flight_tasks.insert(handle.id(), next_key);
    }
}

fn reap_delivery_task(
    joined: Result<(tokio::task::Id, AccountKey), tokio::task::JoinError>,
    in_flight_tasks: &mut HashMap<tokio::task::Id, AccountKey>,
    in_flight_accounts: &mut HashSet<AccountKey>,
    during_shutdown: bool,
) {
    match joined {
        Ok((task_id, done_key)) => {
            in_flight_tasks.remove(&task_id);
            in_flight_accounts.remove(&done_key);
        }
        Err(error) => {
            if let Some(done_key) = in_flight_tasks.remove(&error.id()) {
                in_flight_accounts.remove(&done_key);
            }
            if during_shutdown {
                warn!(%error, "Scrobble delivery worker task failed during shutdown");
            } else {
                warn!(%error, "Scrobble delivery worker task failed");
            }
        }
    }
}

async fn enqueue_event(
    scrobble_state: &ScrobbleState,
    queues: &mut HashMap<AccountKey, VecDeque<QueuedWork>>,
    event: ScrobbleEvent,
) {
    let Some(user_id) = event.user_id() else {
        return;
    };
    let policies = scrobble_state.user_policies(user_id).await;
    if policies.is_empty() {
        return;
    }
    for (generation, policy) in policies {
        if !policy_allows_event(&policy, &event) {
            continue;
        }
        let key = (user_id, policy.provider);
        let queue = queues.entry(key).or_default();
        let work = QueuedWork {
            generation,
            policy,
            event: event.clone(),
        };
        if let Some(dropped_critical) = enqueue_with_coalescing(queue, work, MAX_QUEUE_PER_ACCOUNT)
        {
            warn!(
                user_id = %user_id,
                provider = %key.1,
                dropped = dropped_critical.event.kind_label(),
                "Scrobble per-account queue full; dropped event"
            );
            scrobble_state.push_log(
                user_id,
                key.1,
                dropped_critical.event.kind_label(),
                false,
                "实时同步队列已满，事件已丢弃",
            );
        }
    }
}

fn policy_allows_event(policy: &CachedAccountPolicy, event: &ScrobbleEvent) -> bool {
    match event {
        ScrobbleEvent::Playback { library_id, .. } => {
            policy.scrobble_enabled
                && !library_id.is_some_and(|lid| policy.excluded_library_ids.contains(&lid))
        }
        ScrobbleEvent::PlaystateChanged { library_id, .. } => {
            policy.sync_manual_playstate
                && !library_id.is_some_and(|lid| policy.excluded_library_ids.contains(&lid))
        }
        ScrobbleEvent::FavoriteChanged { library_id, .. } => {
            policy.sync_favorites
                && !library_id.is_some_and(|lid| policy.excluded_library_ids.contains(&lid))
        }
        ScrobbleEvent::LibraryItemsIdentified { .. } => false,
    }
}

/// Inserts `incoming` into a bounded per-account FIFO queue with:
/// 1. Same-session `Progress` / `Pause` / `Unpause` coalescing:
///    - Incoming `Progress` replaces any pending `Progress` for the exact
///      `(item_id, session_id, play_session_id)`.
///    - Incoming `Pause`/`Unpause` replaces any pending `Progress`/`Pause`/`Unpause`
///      for the exact `(item_id, session_id, play_session_id)`.
/// 2. Same-session `Stop` superseding any still-queued `Progress`/`Pause`/`Unpause`
///    for that exact `(item_id, session_id, play_session_id)`.
/// 3. Queue-full protection: evicts oldest `Progress` first, then `Pause`/`Unpause`,
///    then `Start`, never evicting critical `Stop`/`PlaystateChanged`/`FavoriteChanged`.
fn enqueue_with_coalescing(
    queue: &mut VecDeque<QueuedWork>,
    incoming: QueuedWork,
    max_len: usize,
) -> Option<QueuedWork> {
    if let Some((item_id, sess, play_sess)) = incoming.playback_session_key() {
        let target_session = (item_id, sess.to_string(), play_sess.map(str::to_string));
        let same_session = |existing: &QueuedWork| {
            existing.playback_session_key()
                == Some((
                    target_session.0,
                    target_session.1.as_str(),
                    target_session.2.as_deref(),
                ))
        };
        match &incoming.event {
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Progress,
                ..
            } => {
                queue.retain(|existing| {
                    !(existing.is_coalescible_progress() && same_session(existing))
                });
            }
            ScrobbleEvent::Playback {
                kind:
                    ScrobblePlaybackKind::Pause
                    | ScrobblePlaybackKind::Unpause
                    | ScrobblePlaybackKind::Stop,
                ..
            } => {
                queue.retain(|existing| {
                    !(existing.is_coalescible_transient_playback() && same_session(existing))
                });
            }
            _ => {}
        }
    }

    if queue.len() >= max_len {
        return evict_when_full(queue, incoming);
    }

    queue.push_back(incoming);
    None
}

fn evict_when_full(queue: &mut VecDeque<QueuedWork>, incoming: QueuedWork) -> Option<QueuedWork> {
    if let Some(progress_pos) = queue.iter().position(QueuedWork::is_coalescible_progress) {
        queue.remove(progress_pos);
        queue.push_back(incoming);
        return None;
    }
    if incoming.is_coalescible_progress() {
        return None;
    }
    if let Some(pause_pos) = queue
        .iter()
        .position(QueuedWork::is_coalescible_pause_unpause)
    {
        queue.remove(pause_pos);
        queue.push_back(incoming);
        return None;
    }
    if incoming.is_coalescible_pause_unpause() {
        return None;
    }
    if let Some(start_pos) = queue.iter().position(QueuedWork::is_non_critical_start) {
        queue.remove(start_pos);
        queue.push_back(incoming);
        return None;
    }
    if incoming.is_non_critical_start() {
        // Do not evict a critical Stop / PlaystateChanged / FavoriteChanged
        // in order to enqueue a lower-priority Start.
        return Some(incoming);
    }
    let dropped = queue.pop_front();
    queue.push_back(incoming);
    dropped
}

fn pick_next_ready_account(
    queues: &HashMap<AccountKey, VecDeque<QueuedWork>>,
    in_flight: &HashSet<AccountKey>,
    prioritize_critical: bool,
) -> Option<AccountKey> {
    let mut best: Option<(bool, AccountKey)> = None;
    for (&key, queue) in queues {
        if queue.is_empty() || in_flight.contains(&key) {
            continue;
        }
        let has_critical = queue.iter().any(|w| !w.is_coalescible_transient_playback());
        if prioritize_critical {
            match best {
                None => best = Some((has_critical, key)),
                Some((best_crit, _)) if has_critical && !best_crit => {
                    best = Some((has_critical, key));
                }
                _ => {}
            }
        } else {
            return Some(key);
        }
    }
    best.map(|(_, k)| k)
}

enum WorkBatch {
    Single(QueuedWork),
    PlaystateMerged {
        generation: u64,
        policy: CachedAccountPolicy,
        played: bool,
        items: Vec<(i64, DateTime<Utc>)>,
    },
    FavoritesMerged {
        generation: u64,
        policy: CachedAccountPolicy,
        is_favorite: bool,
        item_ids: Vec<i64>,
    },
}

fn pop_next_batch(
    queues: &mut HashMap<AccountKey, VecDeque<QueuedWork>>,
    key: AccountKey,
    shutting_down: bool,
) -> Option<WorkBatch> {
    let queue = queues.get_mut(&key)?;
    if shutting_down {
        // During shutdown, prioritize critical events over stale progress/pauses.
        if let Some(pos) = queue
            .iter()
            .position(|w| !w.is_coalescible_transient_playback())
            && pos > 0
            && let Some(item) = queue.remove(pos)
        {
            queue.push_front(item);
        }
    }

    let first = queue.pop_front()?;
    match &first.event {
        ScrobbleEvent::PlaystateChanged {
            played,
            occurred_at,
            item_ids,
            ..
        } => {
            let target_played = *played;
            let mut merged: Vec<(i64, DateTime<Utc>)> =
                item_ids.iter().map(|id| (*id, *occurred_at)).collect();
            let generation = first.generation;
            let policy = first.policy;

            while merged.len() < SYNC_BATCH_CHUNK_SIZE {
                let can_merge = queue.front().is_some_and(|next| {
                    next.generation == generation
                        && matches!(
                            &next.event,
                            ScrobbleEvent::PlaystateChanged { played: p, .. } if *p == target_played
                        )
                });
                if !can_merge {
                    break;
                }
                if let Some(next) = queue.pop_front()
                    && let ScrobbleEvent::PlaystateChanged {
                        item_ids: next_ids,
                        occurred_at: next_at,
                        ..
                    } = next.event
                {
                    merged.extend(next_ids.into_iter().map(|id| (id, next_at)));
                }
            }
            Some(WorkBatch::PlaystateMerged {
                generation,
                policy,
                played: target_played,
                items: merged,
            })
        }
        ScrobbleEvent::FavoriteChanged {
            is_favorite,
            item_id,
            ..
        } => {
            let target_fav = *is_favorite;
            let mut merged_ids = vec![*item_id];
            let generation = first.generation;
            let policy = first.policy;

            while merged_ids.len() < SYNC_BATCH_CHUNK_SIZE {
                let can_merge = queue.front().is_some_and(|next| {
                    next.generation == generation
                        && matches!(
                            &next.event,
                            ScrobbleEvent::FavoriteChanged { is_favorite: f, .. } if *f == target_fav
                        )
                });
                if !can_merge {
                    break;
                }
                if let Some(next) = queue.pop_front()
                    && let ScrobbleEvent::FavoriteChanged {
                        item_id: next_id, ..
                    } = next.event
                {
                    merged_ids.push(next_id);
                }
            }
            Some(WorkBatch::FavoritesMerged {
                generation,
                policy,
                is_favorite: target_fav,
                item_ids: merged_ids,
            })
        }
        ScrobbleEvent::Playback { .. } => Some(WorkBatch::Single(first)),
        ScrobbleEvent::LibraryItemsIdentified { .. } => None,
    }
}

async fn deliver_batch(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    key: AccountKey,
    batch: WorkBatch,
    rate_budget: Duration,
) {
    let (user_id, provider) = key;
    let current_gen = scrobble_state.current_account_generation(key).await;
    match batch {
        WorkBatch::Single(work) => {
            if current_gen != Some(work.generation) {
                debug!(%user_id, %provider, "Dropping stale scrobble event after account config reload");
                return;
            }
            if let ScrobbleEvent::Playback {
                kind,
                item_id,
                position_ticks,
                run_time_ticks,
                played_to_completion,
                ..
            } = work.event
            {
                deliver_playback(
                    app_state,
                    scrobble_state,
                    &work.policy,
                    kind,
                    item_id,
                    position_ticks,
                    run_time_ticks,
                    played_to_completion,
                    rate_budget,
                )
                .await;
            }
        }
        WorkBatch::PlaystateMerged {
            generation,
            policy,
            played,
            items,
        } => {
            if current_gen != Some(generation) {
                debug!(%user_id, %provider, "Dropping stale playstate event after account config reload");
                return;
            }
            deliver_playstate_batch(
                app_state,
                scrobble_state,
                &policy,
                played,
                items,
                rate_budget,
            )
            .await;
        }
        WorkBatch::FavoritesMerged {
            generation,
            policy,
            is_favorite,
            item_ids,
        } => {
            if current_gen != Some(generation) {
                debug!(%user_id, %provider, "Dropping stale favorite event after account config reload");
                return;
            }
            deliver_favorites_batch(
                app_state,
                scrobble_state,
                &policy,
                is_favorite,
                item_ids,
                rate_budget,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver_playback(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    kind: ScrobblePlaybackKind,
    item_id: i64,
    position_ticks: Option<i64>,
    run_time_ticks: Option<i64>,
    played_to_completion: bool,
    rate_budget: Duration,
) {
    let account_key = (policy.user_id, policy.provider);
    if kind == ScrobblePlaybackKind::Progress && scrobble_state.is_progress_backed_off(account_key)
    {
        debug!(
            user_id = %policy.user_id,
            provider = %policy.provider,
            %item_id,
            "Skipping scrobble progress during active 429 backoff window"
        );
        return;
    }

    let targets =
        match emby_db::repo::scrobble::resolve_media_targets(&app_state.db, &[item_id]).await {
            Ok(rows) => rows,
            Err(err) => {
                warn!(%item_id, error = %err, "Failed to resolve media target for scrobble");
                return;
            }
        };
    let Some(target) = targets.into_iter().next() else {
        return;
    };
    if policy.excluded_library_ids.contains(&target.library_id) {
        return;
    }

    let effective_runtime = run_time_ticks.or(target.run_time_ticks);
    let Some(progress) = compute_scrobble_progress(
        kind,
        position_ticks,
        effective_runtime,
        played_to_completion,
    ) else {
        debug!(
            %item_id,
            ?kind,
            "Skipping scrobble because runtime is unknown and playback did not complete"
        );
        return;
    };

    let Some((mut payload, label)) = build_scrobble_media_payload(&target) else {
        return;
    };
    payload["progress"] = json!((progress * 100.0).round() / 100.0);

    let action_path = playback_action_path(kind);
    let ctx = policy.request_context(app_state, rate_budget);
    let outcome = scrobble_state
        .client
        .scrobble(ctx, action_path, &payload)
        .await;
    handle_playback_scrobble_outcome(
        app_state,
        scrobble_state,
        policy,
        kind,
        played_to_completion,
        &target,
        &label,
        progress,
        action_path,
        ctx,
        outcome,
    )
    .await;
}

fn playback_action_path(kind: ScrobblePlaybackKind) -> &'static str {
    match kind {
        ScrobblePlaybackKind::Start
        | ScrobblePlaybackKind::Progress
        | ScrobblePlaybackKind::Unpause => "start",
        ScrobblePlaybackKind::Pause => "pause",
        ScrobblePlaybackKind::Stop => "stop",
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_playback_scrobble_outcome(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    kind: ScrobblePlaybackKind,
    played_to_completion: bool,
    target: &ScrobbleMediaTarget,
    label: &str,
    progress: f64,
    action_path: &'static str,
    ctx: ScrobbleRequestContext<'_>,
    outcome: Result<crate::scrobble::client::ScrobbleActionResult, ScrobbleClientError>,
) {
    let account_key = (policy.user_id, policy.provider);
    match outcome {
        Ok(res) => {
            let detail = if res.duplicate {
                format!("{label} ({progress:.1}%) — 1 小时内重复上报已幂等跳过")
            } else {
                format!("{label} ({progress:.1}%) → {}", res.action)
            };
            scrobble_state.push_log(
                policy.user_id,
                policy.provider,
                format!("scrobble.{action_path}"),
                true,
                detail,
            );
            record_delivery_status(app_state, policy, None).await;
            if kind == ScrobblePlaybackKind::Stop && played_to_completion {
                deliver_multi_episode_completion_tail(
                    app_state,
                    scrobble_state,
                    policy,
                    target,
                    ctx,
                )
                .await;
            }
        }
        Err(err) => {
            if let ScrobbleClientError::RateLimited { retry_after } = &err {
                scrobble_state
                    .backoff_progress(account_key, (*retry_after).max(PROGRESS_RATE_LIMIT_BACKOFF));
                if kind == ScrobblePlaybackKind::Progress {
                    info!(
                        user_id = %policy.user_id,
                        provider = %policy.provider,
                        retry_after_secs = retry_after.as_secs(),
                        "Scrobble progress keepalive rate-limited (429); backing off progress updates"
                    );
                    return;
                }
            }
            record_delivery_failure(
                app_state,
                scrobble_state,
                policy,
                &format!("scrobble.{action_path}"),
                Some(label),
                "Scrobble delivery failed",
                err,
            )
            .await;
        }
    }
}

async fn deliver_multi_episode_completion_tail(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    target: &ScrobbleMediaTarget,
    ctx: ScrobbleRequestContext<'_>,
) {
    if target.entity_type != "Episode" {
        return;
    }
    let (Some(season), Some(start)) = (target.season_number, target.episode_number) else {
        return;
    };
    let end = resolve_episode_range_end(
        season,
        start,
        target.episode_end_number,
        target.media_path.as_deref(),
    );
    if end <= start {
        return;
    }
    let show_ids =
        resolve_episode_series_ids(target.series_provider_ids.as_ref(), &target.provider_ids);
    if show_ids.is_empty() {
        return;
    }
    let watched_at = Utc::now();
    let extra_entries: Vec<EpisodeHistoryEntry> = ((start + 1)..=end)
        .map(|num| EpisodeHistoryEntry {
            show_ids: show_ids.clone(),
            season,
            number: num,
            episode_ids: None,
            watched_at,
        })
        .collect();
    for extra_payload in
        build_history_payload_chunks(&[], &extra_entries, true, SYNC_BATCH_CHUNK_SIZE)
    {
        match scrobble_state
            .client
            .sync_history(ctx, false, &extra_payload, None)
            .await
        {
            Ok(counts) => {
                scrobble_state.push_log(
                    policy.user_id,
                    policy.provider,
                    "history.add",
                    true,
                    format!(
                        "多集合并文件附加剧集 S{season:02}E{:02}-E{end:02} 已标记已看 ({})",
                        start + 1,
                        counts.added_episodes
                    ),
                );
            }
            Err(err) => {
                record_delivery_failure(
                    app_state,
                    scrobble_state,
                    policy,
                    "history.add",
                    None,
                    "Multi-episode completion tail sync failed",
                    err,
                )
                .await;
                break;
            }
        }
    }
}

async fn deliver_playstate_batch(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    played: bool,
    items: Vec<(i64, DateTime<Utc>)>,
    rate_budget: Duration,
) {
    let mut timestamp_by_id: HashMap<i64, DateTime<Utc>> = HashMap::new();
    let mut unique_ids = Vec::new();
    for (id, at) in items {
        if timestamp_by_id.insert(id, at).is_none() {
            unique_ids.push(id);
        }
    }
    let targets =
        match emby_db::repo::scrobble::resolve_media_targets(&app_state.db, &unique_ids).await {
            Ok(rows) => rows,
            Err(err) => {
                warn!(error = %err, "Failed to resolve playstate targets for scrobble");
                return;
            }
        };

    // Filter to Movie/Episode, respect excluded libraries, and deduplicate by
    // `user_data_key` so multi-version & tree expansions collapse cleanly.
    let mut seen_keys = HashSet::new();
    let mut movies: Vec<(ExternalMediaIds, String, Option<i32>, DateTime<Utc>)> = Vec::new();
    let mut episodes: Vec<EpisodeHistoryEntry> = Vec::new();

    for target in targets {
        if policy.excluded_library_ids.contains(&target.library_id) {
            continue;
        }
        if !seen_keys.insert(target.data_key.clone()) {
            continue;
        }
        let at = timestamp_by_id
            .get(&target.version_id)
            .copied()
            .unwrap_or_else(Utc::now);
        match target.entity_type.as_str() {
            "Movie" => {
                let ids = ExternalMediaIds::from_provider_ids_json(&target.provider_ids);
                if !ids.is_empty() {
                    movies.push((ids, target.name, target.production_year, at));
                }
            }
            "Episode" => {
                let show_ids = resolve_episode_series_ids(
                    target.series_provider_ids.as_ref(),
                    &target.provider_ids,
                );
                if let (Some(season), Some(start)) = (target.season_number, target.episode_number)
                    && !show_ids.is_empty()
                {
                    let end = resolve_episode_range_end(
                        season,
                        start,
                        target.episode_end_number,
                        target.media_path.as_deref(),
                    );
                    let single_ep_ids = (start == end)
                        .then(|| extract_episode_own_ids(&target.provider_ids, &show_ids))
                        .filter(|ids| !ids.is_empty());
                    for num in start..=end {
                        episodes.push(EpisodeHistoryEntry {
                            show_ids: show_ids.clone(),
                            season,
                            number: num,
                            episode_ids: single_ep_ids.clone(),
                            watched_at: at,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if movies.is_empty() && episodes.is_empty() {
        return;
    }

    let chunks = build_history_payload_chunks(&movies, &episodes, played, SYNC_BATCH_CHUNK_SIZE);
    let action_name = if played {
        "history.add"
    } else {
        "history.remove"
    };

    let ctx = policy.request_context(app_state, rate_budget);
    for payload in chunks {
        match scrobble_state
            .client
            .sync_history(ctx, !played, &payload, None)
            .await
        {
            Ok(counts) => {
                let not_found =
                    counts.not_found_movies + counts.not_found_shows + counts.not_found_episodes;
                let detail = if played {
                    format!(
                        "新增电影 {} / 剧集 {}（未匹配 {}）",
                        counts.added_movies, counts.added_episodes, not_found
                    )
                } else {
                    format!(
                        "移除电影 {} / 剧集 {}（未匹配 {}）",
                        counts.deleted_movies, counts.deleted_episodes, not_found
                    )
                };
                scrobble_state.push_log(policy.user_id, policy.provider, action_name, true, detail);
                record_delivery_status(app_state, policy, None).await;
            }
            Err(err) => {
                record_delivery_failure(
                    app_state,
                    scrobble_state,
                    policy,
                    action_name,
                    None,
                    "Manual playstate sync failed",
                    err,
                )
                .await;
                break;
            }
        }
    }
}

async fn deliver_favorites_batch(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    is_favorite: bool,
    item_ids: Vec<i64>,
    rate_budget: Duration,
) {
    let targets =
        match emby_db::repo::scrobble::resolve_media_targets(&app_state.db, &item_ids).await {
            Ok(rows) => rows,
            Err(err) => {
                warn!(error = %err, "Failed to resolve favorite targets for scrobble");
                return;
            }
        };

    // Trakt & DuckLog `/sync/favorites` only support Movies and Shows (Series).
    let mut seen_keys = HashSet::new();
    let mut movie_payloads = Vec::new();
    let mut show_payloads = Vec::new();

    for target in targets {
        if policy.excluded_library_ids.contains(&target.library_id) {
            continue;
        }
        if !seen_keys.insert(target.data_key.clone()) {
            continue;
        }
        let ids = ExternalMediaIds::from_provider_ids_json(&target.provider_ids);
        let Some(ids_json) = ids.to_trakt_ids_json() else {
            continue;
        };
        let mut entry = json!({ "ids": ids_json, "title": target.name });
        if let Some(year) = target.production_year {
            entry["year"] = json!(year);
        }
        match target.entity_type.as_str() {
            "Movie" => movie_payloads.push(entry),
            "Series" => show_payloads.push(entry),
            _ => {}
        }
    }

    if movie_payloads.is_empty() && show_payloads.is_empty() {
        return;
    }

    let mut payload = serde_json::Map::new();
    if !movie_payloads.is_empty() {
        payload.insert("movies".into(), Value::Array(movie_payloads));
    }
    if !show_payloads.is_empty() {
        payload.insert("shows".into(), Value::Array(show_payloads));
    }

    let action_name = if is_favorite {
        "favorite.add"
    } else {
        "favorite.remove"
    };
    let ctx = policy.request_context(app_state, rate_budget);
    match scrobble_state
        .client
        .sync_favorites(ctx, !is_favorite, &Value::Object(payload))
        .await
    {
        Ok(counts) => {
            let detail = if is_favorite {
                format!(
                    "已收藏（电影 {} / 未匹配 {}）",
                    counts.added_movies,
                    counts.not_found_movies + counts.not_found_shows
                )
            } else {
                format!(
                    "已取消收藏（电影 {} / 未匹配 {}）",
                    counts.deleted_movies,
                    counts.not_found_movies + counts.not_found_shows
                )
            };
            scrobble_state.push_log(policy.user_id, policy.provider, action_name, true, detail);
        }
        Err(err) => {
            record_delivery_failure(
                app_state,
                scrobble_state,
                policy,
                action_name,
                None,
                "Favorite sync failed",
                err,
            )
            .await;
        }
    }
}

async fn record_delivery_status(
    app_state: &AppState,
    policy: &CachedAccountPolicy,
    error: Option<&str>,
) {
    if let Err(err) = emby_db::repo::scrobble::record_error(
        &app_state.db,
        policy.user_id,
        policy.provider.as_str(),
        policy.binding_version,
        error,
    )
    .await
    {
        debug!(?err, "Could not update scrobble delivery status");
    }
}

async fn record_delivery_failure(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    policy: &CachedAccountPolicy,
    action: &str,
    log_detail_prefix: Option<&str>,
    warn_msg: &str,
    err: crate::scrobble::ScrobbleClientError,
) {
    if matches!(err, crate::scrobble::ScrobbleClientError::ReauthRequired(_)) {
        scrobble_state
            .evict_account(policy.user_id, policy.provider, policy.binding_version)
            .await;
    }
    let msg = err.to_string();
    warn!(
        user_id = %policy.user_id,
        provider = %policy.provider,
        action,
        error = %msg,
        "{warn_msg}"
    );
    let detail = match log_detail_prefix {
        Some(prefix) => format!("{prefix}: {msg}"),
        None => msg.clone(),
    };
    scrobble_state.push_log(policy.user_id, policy.provider, action, false, detail);
    record_delivery_status(app_state, policy, Some(&msg)).await;
}

/// Computes scrobble progress percentage (0.0..=100.0):
/// - Explicit completion always sends `100.0` so remote records a watch even if
///   local position is missing or below the remote account's custom threshold.
/// - `Start` / `Unpause` with unknown runtime sends `0.0`.
/// - `Pause` / `Stop` with unknown runtime and `!played_to_completion` returns
///   `None` (prevents division by zero and avoids sending bogus 0%/100%).
pub fn compute_scrobble_progress(
    kind: ScrobblePlaybackKind,
    position_ticks: Option<i64>,
    run_time_ticks: Option<i64>,
    played_to_completion: bool,
) -> Option<f64> {
    if played_to_completion && matches!(kind, ScrobblePlaybackKind::Stop) {
        return Some(100.0);
    }
    match run_time_ticks.filter(|&rt| rt > 0) {
        Some(rt) => {
            let pos = position_ticks.unwrap_or(0).max(0);
            Some(((pos as f64 / rt as f64) * 100.0).clamp(0.0, 100.0))
        }
        None => match kind {
            ScrobblePlaybackKind::Start | ScrobblePlaybackKind::Unpause => Some(0.0),
            ScrobblePlaybackKind::Progress
            | ScrobblePlaybackKind::Pause
            | ScrobblePlaybackKind::Stop => None,
        },
    }
}

fn build_scrobble_media_payload(target: &ScrobbleMediaTarget) -> Option<(Value, String)> {
    match target.entity_type.as_str() {
        "Movie" => {
            let ids = ExternalMediaIds::from_provider_ids_json(&target.provider_ids);
            let ids_json = ids.to_trakt_ids_json()?;
            let mut movie = json!({ "ids": ids_json, "title": target.name });
            if let Some(year) = target.production_year {
                movie["year"] = json!(year);
            }
            Some((json!({ "movie": movie }), target.name.clone()))
        }
        "Episode" => {
            let show_ids = resolve_episode_series_ids(
                target.series_provider_ids.as_ref(),
                &target.provider_ids,
            );
            let show_ids_json = show_ids.to_trakt_ids_json()?;
            let season = target.season_number?;
            let number = target.episode_number?;
            let mut show = json!({ "ids": show_ids_json });
            if let Some(name) = target.series_name.as_deref() {
                show["title"] = json!(name);
            }
            if let Some(year) = target.series_year {
                show["year"] = json!(year);
            }
            let mut episode = json!({
                "season": season,
                "number": number,
            });
            let ep_ids = extract_episode_own_ids(&target.provider_ids, &show_ids);
            if let Some(ep_ids_json) = ep_ids.to_trakt_ids_json() {
                episode["ids"] = ep_ids_json;
            }
            let label = format!(
                "{} S{:02}E{:02}",
                target.series_name.as_deref().unwrap_or(&target.name),
                season,
                number
            );
            Some((
                json!({
                    "show": show,
                    "episode": episode,
                }),
                label,
            ))
        }
        _ => None,
    }
}

/// Groups movies and episodes into Trakt/DuckLog `/sync/history` (or `/remove`)
/// payload chunks of at most `chunk_size` logical items per request.
pub fn build_history_payload_chunks(
    movies: &[(ExternalMediaIds, String, Option<i32>, DateTime<Utc>)],
    episodes: &[EpisodeHistoryEntry],
    include_watched_at: bool,
    chunk_size: usize,
) -> Vec<Value> {
    let chunk_size = chunk_size.max(1);
    let mut payloads = Vec::new();

    for movie_chunk in movies.chunks(chunk_size) {
        let arr: Vec<Value> = movie_chunk
            .iter()
            .filter_map(|(ids, title, year, at)| {
                let ids_json = ids.to_trakt_ids_json()?;
                let mut obj = json!({ "ids": ids_json, "title": title });
                if let Some(y) = year {
                    obj["year"] = json!(y);
                }
                if include_watched_at {
                    obj["watched_at"] =
                        json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                }
                Some(obj)
            })
            .collect();
        if !arr.is_empty() {
            payloads.push(json!({ "movies": arr }));
        }
    }

    for ep_chunk in episodes.chunks(chunk_size) {
        let shows = group_episodes_for_trakt(ep_chunk, include_watched_at);
        if !shows.is_empty() {
            payloads.push(json!({ "shows": shows }));
        }
    }

    payloads
}

pub fn group_episodes_for_trakt(
    episodes: &[EpisodeHistoryEntry],
    include_watched_at: bool,
) -> Vec<Value> {
    // Group by canonical show key -> season -> episode list.
    #[allow(clippy::type_complexity)]
    let mut grouped: BTreeMap<
        String,
        (
            ExternalMediaIds,
            BTreeMap<i32, Vec<(i32, Option<ExternalMediaIds>, DateTime<Utc>)>>,
        ),
    > = BTreeMap::new();
    for entry in episodes {
        let Some(key) = canonical_ids_group_key(&entry.show_ids) else {
            continue;
        };
        let show_entry = grouped
            .entry(key)
            .or_insert_with(|| (entry.show_ids.clone(), BTreeMap::new()));
        show_entry.1.entry(entry.season).or_default().push((
            entry.number,
            entry.episode_ids.clone(),
            entry.watched_at,
        ));
    }

    let mut shows = Vec::with_capacity(grouped.len());
    for (_, (ids, seasons_map)) in grouped {
        let Some(ids_json) = ids.to_trakt_ids_json() else {
            continue;
        };
        let mut seasons_arr = Vec::with_capacity(seasons_map.len());
        for (season_num, eps) in seasons_map {
            let eps_arr: Vec<Value> = eps
                .into_iter()
                .map(|(num, ep_ids, at)| {
                    let mut ep_obj = json!({ "number": num });
                    if let Some(ep_ids_json) = ep_ids
                        .as_ref()
                        .and_then(ExternalMediaIds::to_trakt_ids_json)
                    {
                        ep_obj["ids"] = ep_ids_json;
                    }
                    if include_watched_at {
                        ep_obj["watched_at"] =
                            json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                    }
                    ep_obj
                })
                .collect();
            seasons_arr.push(json!({
                "number": season_num,
                "episodes": eps_arr,
            }));
        }
        shows.push(json!({
            "ids": ids_json,
            "seasons": seasons_arr,
        }));
    }
    shows
}

fn canonical_ids_group_key(ids: &ExternalMediaIds) -> Option<String> {
    if let Some(tmdb) = ids.tmdb {
        return Some(format!("tmdb:{tmdb}"));
    }
    if let Some(imdb) = ids.imdb.as_deref() {
        return Some(format!("imdb:{}", imdb.to_ascii_lowercase()));
    }
    ids.tvdb.map(|tvdb| format!("tvdb:{tvdb}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_policy(user_id: Uuid) -> CachedAccountPolicy {
        CachedAccountPolicy {
            user_id,
            provider: ScrobbleProvider::Trakt,
            binding_version: 1,
            scrobble_enabled: true,
            sync_manual_playstate: true,
            sync_favorites: true,
            excluded_library_ids: HashSet::new(),
        }
    }

    fn playback_work(
        user_id: Uuid,
        item_id: i64,
        session_id: &str,
        kind: ScrobblePlaybackKind,
        pos: i64,
    ) -> QueuedWork {
        QueuedWork {
            generation: 1,
            policy: dummy_policy(user_id),
            event: ScrobbleEvent::Playback {
                kind,
                user_id,
                item_id,
                library_id: None,
                session_id: session_id.into(),
                play_session_id: Some("ps1".into()),
                position_ticks: Some(pos),
                run_time_ticks: Some(1000),
                played_to_completion: false,
            },
        }
    }

    #[test]
    fn coalesces_pause_unpause_only_within_same_session() {
        let user = Uuid::new_v4();
        let item = 10_i64;
        let mut q = VecDeque::new();

        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s1", ScrobblePlaybackKind::Pause, 100),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s2", ScrobblePlaybackKind::Pause, 200),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s1", ScrobblePlaybackKind::Unpause, 150),
            64,
        );

        assert_eq!(
            q.len(),
            2,
            "different sessions must not overwrite each other"
        );
        match &q[0].event {
            ScrobbleEvent::Playback {
                kind,
                session_id,
                position_ticks,
                ..
            } => {
                assert_eq!(*kind, ScrobblePlaybackKind::Pause);
                assert_eq!(session_id, "s2");
                assert_eq!(*position_ticks, Some(200));
            }
            _ => panic!("expected playback"),
        }
        match &q[1].event {
            ScrobbleEvent::Playback {
                kind,
                session_id,
                position_ticks,
                ..
            } => {
                assert_eq!(*kind, ScrobblePlaybackKind::Unpause);
                assert_eq!(session_id, "s1");
                assert_eq!(*position_ticks, Some(150));
            }
            _ => panic!("expected playback"),
        }
    }

    #[test]
    fn stop_supersedes_same_item_pause_but_preserves_other_episode_events() {
        let user = Uuid::new_v4();
        let ep1 = 20_i64;
        let ep2 = 21_i64;
        let mut q = VecDeque::new();

        enqueue_with_coalescing(
            &mut q,
            playback_work(user, ep1, "s1", ScrobblePlaybackKind::Pause, 500),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, ep1, "s1", ScrobblePlaybackKind::Stop, 950),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, ep2, "s1", ScrobblePlaybackKind::Start, 0),
            64,
        );

        assert_eq!(q.len(), 2);
        assert!(
            matches!(q[0].event, ScrobbleEvent::Playback { kind: ScrobblePlaybackKind::Stop, item_id, .. } if item_id == ep1)
        );
        assert!(
            matches!(q[1].event, ScrobbleEvent::Playback { kind: ScrobblePlaybackKind::Start, item_id, .. } if item_id == ep2)
        );
    }

    #[test]
    fn full_queue_evicts_pause_before_dropping_critical_stop() {
        let user = Uuid::new_v4();
        let mut q = VecDeque::new();

        enqueue_with_coalescing(
            &mut q,
            playback_work(user, 30, "s1", ScrobblePlaybackKind::Pause, 10),
            2,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, 31, "s2", ScrobblePlaybackKind::Start, 0),
            2,
        );
        let dropped = enqueue_with_coalescing(
            &mut q,
            playback_work(user, 32, "s3", ScrobblePlaybackKind::Stop, 900),
            2,
        );

        assert!(
            dropped.is_none(),
            "pause should be evicted without dropping critical events"
        );
        assert_eq!(q.len(), 2);
        assert!(q.iter().all(|w| !w.is_coalescible_pause_unpause()));
    }

    #[test]
    fn full_queue_start_does_not_evict_critical_stop() {
        let user = Uuid::new_v4();
        let stop1 = 40_i64;
        let stop2 = 41_i64;
        let mut q = VecDeque::new();

        enqueue_with_coalescing(
            &mut q,
            playback_work(user, stop1, "s1", ScrobblePlaybackKind::Stop, 900),
            2,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, stop2, "s2", ScrobblePlaybackKind::Stop, 950),
            2,
        );
        let dropped = enqueue_with_coalescing(
            &mut q,
            playback_work(user, 42, "s3", ScrobblePlaybackKind::Start, 0),
            2,
        );

        assert!(
            dropped.is_some(),
            "non-critical Start should be dropped when queue holds only critical Stop events"
        );
        assert_eq!(q.len(), 2);
        assert!(q.iter().all(|w| matches!(
            w.event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Stop,
                ..
            }
        )));
    }

    #[test]
    fn progress_calculation_handles_completion_and_unknown_runtime() {
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Stop, None, None, true),
            Some(100.0)
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Stop, Some(100), Some(1000), true),
            Some(100.0)
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Start, None, None, false),
            Some(0.0)
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Pause, Some(100), None, false),
            None
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Stop, Some(100), Some(0), false),
            None
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Pause, Some(250), Some(1000), false),
            Some(25.0)
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Progress, Some(250), None, false),
            None,
            "Progress with unknown runtime must return None rather than sending bogus 0%"
        );
        assert_eq!(
            compute_scrobble_progress(ScrobblePlaybackKind::Progress, Some(500), Some(1000), false),
            Some(50.0)
        );
    }

    #[test]
    fn progress_coalesces_within_session_and_is_superseded_by_pause_or_stop() {
        let user = Uuid::new_v4();
        let item = 77_i64;
        let mut q = VecDeque::new();

        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s1", ScrobblePlaybackKind::Progress, 200),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s2", ScrobblePlaybackKind::Progress, 300),
            64,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s1", ScrobblePlaybackKind::Progress, 450),
            64,
        );
        assert_eq!(q.len(), 2);
        assert!(matches!(
            q[1].event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Progress,
                position_ticks: Some(450),
                ..
            }
        ));

        // Pause on s1 supersedes pending Progress on s1 while preserving s2's Progress.
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s1", ScrobblePlaybackKind::Pause, 460),
            64,
        );
        assert_eq!(q.len(), 2);
        assert!(matches!(
            q[1].event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Pause,
                position_ticks: Some(460),
                ..
            }
        ));

        // Stop on s2 supersedes pending Progress on s2.
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, item, "s2", ScrobblePlaybackKind::Stop, 950),
            64,
        );
        assert_eq!(q.len(), 2);
        assert!(matches!(
            q[0].event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Pause,
                ..
            }
        ));
        assert!(matches!(
            q[1].event,
            ScrobbleEvent::Playback {
                kind: ScrobblePlaybackKind::Stop,
                ..
            }
        ));
    }

    #[test]
    fn full_queue_evicts_progress_first_before_pause_start_or_stop() {
        let user = Uuid::new_v4();
        let mut q = VecDeque::new();
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, 1, "s1", ScrobblePlaybackKind::Pause, 100),
            2,
        );
        enqueue_with_coalescing(
            &mut q,
            playback_work(user, 2, "s2", ScrobblePlaybackKind::Progress, 200),
            2,
        );
        let dropped = enqueue_with_coalescing(
            &mut q,
            playback_work(user, 3, "s3", ScrobblePlaybackKind::Stop, 900),
            2,
        );
        assert!(dropped.is_none());
        assert_eq!(q.len(), 2);
        assert!(q.iter().all(|w| !w.is_coalescible_progress()));
    }

    #[test]
    fn progress_rate_limit_backoff_enforces_minimum_10_minute_window() {
        let state = ScrobbleState::new();
        let key = (Uuid::new_v4(), ScrobbleProvider::Trakt);
        let t0 = Instant::now();

        assert!(!state.is_progress_backed_off_at(key, t0));
        // Even a 5-second Retry-After enforces at least PROGRESS_RATE_LIMIT_BACKOFF (10m).
        state.backoff_progress_at(key, t0, Duration::from_secs(5));
        assert!(state.is_progress_backed_off_at(key, t0 + Duration::from_secs(599)));
        assert!(!state.is_progress_backed_off_at(key, t0 + Duration::from_secs(600)));

        // Larger server Retry-After (e.g. 20m) is preserved in full.
        state.backoff_progress_at(key, t0, Duration::from_secs(20 * 60));
        assert!(state.is_progress_backed_off_at(key, t0 + Duration::from_secs(19 * 60)));
        assert!(!state.is_progress_backed_off_at(key, t0 + Duration::from_secs(20 * 60 + 1)));
    }

    #[test]
    fn outbound_scrobble_and_history_attach_episode_ids_only_when_unambiguous() {
        let target = ScrobbleMediaTarget {
            version_id: 500,
            entity_type: "Episode".into(),
            library_id: 1,
            data_key: "ep:1".into(),
            name: "Pilot".into(),
            production_year: Some(2008),
            provider_ids: json!({ "Tmdb": "62085", "Tvdb": "349232", "Imdb": "tt0959621" }),
            season_number: Some(1),
            episode_number: Some(1),
            episode_end_number: None,
            media_path: Some("/tv/Breaking.Bad.S01E01.mkv".into()),
            series_name: Some("Breaking Bad".into()),
            series_year: Some(2008),
            series_provider_ids: Some(json!({ "Tmdb": "1396" })),
            run_time_ticks: Some(30_000_000_000),
        };
        let (scrobble_payload, _) = build_scrobble_media_payload(&target).unwrap();
        assert_eq!(scrobble_payload["episode"]["ids"]["tmdb"], 62085);
        assert_eq!(scrobble_payload["episode"]["ids"]["tvdb"], 349232);
        assert_eq!(scrobble_payload["episode"]["ids"]["imdb"], "tt0959621");

        let show_ids = ExternalMediaIds {
            tmdb: Some(1396),
            imdb: None,
            tvdb: None,
        };
        let ep_ids = extract_episode_own_ids(&target.provider_ids, &show_ids);
        let now = Utc::now();
        let entries = vec![
            // Single episode -> includes episode.ids
            EpisodeHistoryEntry {
                show_ids: show_ids.clone(),
                season: 1,
                number: 1,
                episode_ids: Some(ep_ids),
                watched_at: now,
            },
            // Multi-episode E02-E03 -> omits episode.ids
            EpisodeHistoryEntry {
                show_ids: show_ids.clone(),
                season: 1,
                number: 2,
                episode_ids: None,
                watched_at: now,
            },
            EpisodeHistoryEntry {
                show_ids,
                season: 1,
                number: 3,
                episode_ids: None,
                watched_at: now,
            },
        ];
        let grouped = group_episodes_for_trakt(&entries, true);
        let eps_json = grouped[0]["seasons"][0]["episodes"].as_array().unwrap();
        assert_eq!(eps_json.len(), 3);
        assert_eq!(eps_json[0]["ids"]["tmdb"], 62085);
        assert!(eps_json[1].get("ids").is_none());
        assert!(eps_json[2].get("ids").is_none());
    }
}
