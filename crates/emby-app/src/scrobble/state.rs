//! Account generations, per-user policy snapshots, logging and progress backoff.
use chrono::Utc;
use dashmap::DashMap;
use emby_core::{concurrency::InflightClaimSet, error::AppResult, state::AppState};
use emby_db::models::UserScrobbleAccountRow;
pub use emby_dto::admin::ScrobbleLogEntry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use uuid::Uuid;

use super::client::{ScrobbleClient, ScrobbleRequestContext};
use super::provider::{ScrobbleProvider, ScrobbleRuntimeOverrides};

const MAX_LOG_ENTRIES_PER_ACCOUNT: usize = 50;
pub const PROGRESS_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(10 * 60);

pub(super) type AccountKey = (Uuid, ScrobbleProvider);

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
    pub(super) fn request_context<'a>(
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
/// `ScrobbleDispatcher`, and scheduled tasks (`scheduled_tasks.rs`).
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
