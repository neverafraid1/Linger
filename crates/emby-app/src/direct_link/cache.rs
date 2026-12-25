use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use emby_core::concurrency::lock_unpoisoned;
use tokio::sync::watch;
use uuid::Uuid;

use super::{DirectLinkConfig, DirectLinkContext, DirectLinkRequestType, Redirect, ResolverResult};

const MAX_ENTRIES: usize = 2048;
const TRANSIENT_FAILURE_TTL: Duration = Duration::from_secs(5);

pub(super) fn clamped_ttl(config: &DirectLinkConfig, ttl: Option<u64>) -> u64 {
    ttl.unwrap_or(config.default_cache_ttl_seconds)
        .min(config.max_cache_ttl_seconds)
}

#[allow(dead_code)]
pub(super) fn fallback_negative_ttl(config: &DirectLinkConfig) -> Duration {
    if config.max_cache_ttl_seconds == 0 {
        return Duration::ZERO;
    }
    Duration::from_secs(config.default_cache_ttl_seconds.clamp(1, 30))
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct CacheKey {
    pub user_id: Uuid,
    item_id: Option<i64>,
    path: String,
    request_type: DirectLinkRequestType,
    user_agent: Option<String>,
    client_ip: Option<IpAddr>,
}

impl From<&DirectLinkContext> for CacheKey {
    fn from(ctx: &DirectLinkContext) -> Self {
        Self {
            user_id: ctx.user_id,
            item_id: ctx.item_id,
            path: ctx.path.clone(),
            request_type: ctx.request_type,
            user_agent: ctx.user_agent.clone(),
            client_ip: ctx.client_ip,
        }
    }
}

struct Entry {
    redirect: Arc<Redirect>,
    expires_at: Instant,
    last_used: u64,
}

#[derive(Clone)]
struct NegativeEntry {
    result: ResolverResult,
    expires_at: Instant,
    last_used: u64,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<CacheKey, Entry>,
    negative_entries: HashMap<CacheKey, NegativeEntry>,
    // A sequence number orders accesses even when the system clock has coarse resolution.
    sequence: u64,
    in_flight: HashMap<CacheKey, watch::Receiver<Option<ResolverResult>>>,
}

impl CacheState {
    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<Arc<Redirect>> {
        let entry = self.entries.get_mut(key)?;
        if entry.expires_at <= now {
            self.entries.remove(key);
            return None;
        }
        self.sequence += 1;
        entry.last_used = self.sequence;
        Some(entry.redirect.clone())
    }

    fn get_negative(&mut self, key: &CacheKey, now: Instant) -> Option<ResolverResult> {
        let entry = self.negative_entries.get_mut(key)?;
        if entry.expires_at <= now {
            self.negative_entries.remove(key);
            return None;
        }
        self.sequence += 1;
        entry.last_used = self.sequence;
        Some(entry.result.clone())
    }

    fn lookup_cached(&mut self, key: &CacheKey, now: Instant) -> Option<ResolverResult> {
        if let Some(redirect) = self.get(key, now) {
            return Some(Ok(Some(redirect)));
        }
        self.get_negative(key, now)
    }

    fn purge(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires_at > now);
        self.negative_entries
            .retain(|_, entry| entry.expires_at > now);
    }

    #[allow(dead_code)]
    fn clear(&mut self) {
        self.entries.clear();
        self.negative_entries.clear();
    }

    fn insert(&mut self, key: CacheKey, redirect: Arc<Redirect>, now: Instant) {
        let ttl = redirect.ttl_seconds;
        if ttl == 0 {
            return;
        }
        let margin = if ttl >= 60 { 15 } else { ttl / 4 };
        let lifetime = Duration::from_secs(ttl.saturating_sub(margin).max(1));
        self.purge(now);
        self.negative_entries.remove(&key);
        self.sequence += 1;
        self.entries.insert(
            key,
            Entry {
                redirect,
                expires_at: now + lifetime,
                last_used: self.sequence,
            },
        );
        if self.entries.len() > MAX_ENTRIES
            && let Some((oldest, _)) = self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
        {
            let oldest = oldest.clone();
            self.entries.remove(&oldest);
        }
    }

    #[allow(dead_code)]
    fn insert_negative(
        &mut self,
        key: CacheKey,
        result: ResolverResult,
        ttl: Duration,
        now: Instant,
    ) {
        if ttl.is_zero() {
            return;
        }
        self.purge(now);
        self.entries.remove(&key);
        self.sequence += 1;
        self.negative_entries.insert(
            key,
            NegativeEntry {
                result,
                expires_at: now + ttl,
                last_used: self.sequence,
            },
        );
        if self.negative_entries.len() > MAX_ENTRIES
            && let Some((oldest, _)) = self
                .negative_entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
        {
            let oldest = oldest.clone();
            self.negative_entries.remove(&oldest);
        }
    }

    #[allow(dead_code)]
    fn insert_fallback(&mut self, key: CacheKey, config: &DirectLinkConfig, now: Instant) {
        let ttl = fallback_negative_ttl(config);
        self.insert_negative(key, Ok(None), ttl, now);
    }

    #[allow(dead_code)]
    fn record_transient_failure(
        &mut self,
        key: CacheKey,
        allow_fallback: bool,
        message: String,
        now: Instant,
    ) {
        if !allow_fallback {
            return;
        }
        self.insert_negative(key, Err(message), TRANSIENT_FAILURE_TTL, now);
    }
}

#[derive(Default)]
pub(super) struct Cache {
    state: Mutex<CacheState>,
}

enum Lookup<'a> {
    Hit(ResolverResult),
    Follow(watch::Receiver<Option<ResolverResult>>),
    Lead(Leader<'a>),
}

// The only sender lives in the leader future. Dropping it without publishing a
// result closes every follower's channel, even on cancellation or panic.
struct Leader<'a> {
    state: &'a Mutex<CacheState>,
    key: CacheKey,
    sender: watch::Sender<Option<ResolverResult>>,
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(self.state).in_flight.remove(&self.key);
    }
}

impl Cache {
    pub(super) fn entry_count(&self) -> usize {
        let mut state = lock_unpoisoned(&self.state);
        state.purge(Instant::now());
        state.entries.len()
    }

    #[allow(dead_code)]
    pub(super) fn clear(&self) {
        lock_unpoisoned(&self.state).clear();
    }

    #[allow(dead_code)]
    pub(super) fn record_transient_failure(
        &self,
        key: CacheKey,
        allow_fallback: bool,
        message: String,
    ) {
        lock_unpoisoned(&self.state).record_transient_failure(
            key,
            allow_fallback,
            message,
            Instant::now(),
        );
    }

    // Cache lookup and leader election share one critical section. A completed
    // insertion cannot race a miss into a second POST.
    fn lookup(&self, key: CacheKey) -> Lookup<'_> {
        let mut state = lock_unpoisoned(&self.state);
        if let Some(cached) = state.lookup_cached(&key, Instant::now()) {
            return Lookup::Hit(cached);
        }
        if let Some(receiver) = state.in_flight.get(&key) {
            return Lookup::Follow(receiver.clone());
        }
        let (sender, receiver) = watch::channel(None);
        state.in_flight.insert(key.clone(), receiver);
        Lookup::Lead(Leader {
            state: &self.state,
            key,
            sender,
        })
    }

    pub(super) async fn resolve(
        &self,
        key: CacheKey,
        request: impl Future<Output = ResolverResult>,
    ) -> ResolverResult {
        match self.lookup(key) {
            Lookup::Hit(cached) => cached,
            Lookup::Follow(mut receiver) => {
                let _ = receiver.changed().await;
                receiver
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| Err("Direct-link resolver request cancelled".into()))
            }
            Lookup::Lead(leader) => {
                let result = request.await;
                if let Ok(Some(redirect)) = &result {
                    lock_unpoisoned(leader.state).insert(
                        leader.key.clone(),
                        redirect.clone(),
                        Instant::now(),
                    );
                }
                let _ = leader.sender.send(Some(result.clone()));
                result
            }
        }
    }

    #[allow(dead_code)]
    pub(super) async fn resolve_with_config(
        &self,
        key: CacheKey,
        config: &DirectLinkConfig,
        request: impl Future<Output = ResolverResult>,
    ) -> ResolverResult {
        match self.lookup(key) {
            Lookup::Hit(cached) => cached,
            Lookup::Follow(mut receiver) => {
                let _ = receiver.changed().await;
                receiver
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| Err("Direct-link resolver request cancelled".into()))
            }
            Lookup::Lead(leader) => {
                let result = request.await;
                let now = Instant::now();
                {
                    let mut state = lock_unpoisoned(leader.state);
                    match &result {
                        Ok(Some(redirect)) => {
                            state.insert(leader.key.clone(), redirect.clone(), now);
                        }
                        Ok(None) => {
                            state.insert_fallback(leader.key.clone(), config, now);
                        }
                        Err(message) => {
                            state.record_transient_failure(
                                leader.key.clone(),
                                config.allow_fallback,
                                message.clone(),
                                now,
                            );
                        }
                    }
                }
                let _ = leader.sender.send(Some(result.clone()));
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_link::ResolvedDirectLink;
    use futures_util::poll;
    use std::future::pending;

    fn key(id: i64) -> CacheKey {
        CacheKey {
            user_id: Uuid::nil(),
            item_id: Some(id),
            path: "/media/movie.mkv".into(),
            request_type: DirectLinkRequestType::Stream,
            user_agent: Some("player".into()),
            client_ip: Some([192, 0, 2, 1].into()),
        }
    }

    fn redirect(ttl_seconds: u64) -> Arc<Redirect> {
        Arc::new(Redirect {
            link: ResolvedDirectLink {
                url: "https://cdn.example.com/video".into(),
                headers: vec![],
            },
            target_host: "https://cdn.example.com".into(),
            ttl_seconds,
        })
    }

    #[test]
    fn clamps_before_skew_and_never_caches_zero() {
        let config = DirectLinkConfig::default();
        assert_eq!(clamped_ttl(&config, None), 300);
        assert_eq!(clamped_ttl(&config, Some(u64::MAX)), 3600);
        assert_eq!(clamped_ttl(&config, Some(0)), 0);
        let no_cache = DirectLinkConfig {
            max_cache_ttl_seconds: 0,
            ..config
        };
        assert_eq!(clamped_ttl(&no_cache, None), 0);
        assert_eq!(clamped_ttl(&no_cache, Some(300)), 0);

        let mut state = CacheState::default();
        let now = Instant::now();
        state.insert(key(1), redirect(0), now);
        assert!(state.entries.is_empty());
        for (ttl, lifetime) in [(1, 1), (4, 3), (59, 45), (60, 45), (300, 285)] {
            state.insert(key(1), redirect(ttl), now);
            let expires = now + Duration::from_secs(lifetime);
            assert!(
                state
                    .get(&key(1), expires - Duration::from_nanos(1))
                    .is_some()
            );
            assert!(state.get(&key(1), expires).is_none());
        }
    }

    #[test]
    fn purges_expired_and_evicts_least_recently_used_at_2048() {
        let mut state = CacheState::default();
        let now = Instant::now();
        state.insert(key(0), redirect(1), now);
        let later = now + Duration::from_secs(1);
        for id in 1..=2048 {
            state.insert(key(id), redirect(300), later);
        }
        assert_eq!(state.entries.len(), 2048);
        assert!(!state.entries.contains_key(&key(0)));
        assert!(state.get(&key(1), later).is_some());
        state.insert(key(2049), redirect(300), later);
        assert_eq!(state.entries.len(), 2048);
        assert!(state.get(&key(1), later).is_some());
        assert!(state.get(&key(2), later).is_none());
        assert!(state.get(&key(2049), later).is_some());
    }

    #[test]
    fn key_isolates_item_effective_path_request_type_agent_and_ip() {
        let mut state = CacheState::default();
        let now = Instant::now();
        state.insert(key(1), redirect(60), now);
        for other in [
            key(2),
            CacheKey {
                path: "/other".into(),
                ..key(1)
            },
            CacheKey {
                request_type: DirectLinkRequestType::Download,
                ..key(1)
            },
            CacheKey {
                user_agent: Some("other".into()),
                ..key(1)
            },
            CacheKey {
                client_ip: Some([192, 0, 2, 2].into()),
                ..key(1)
            },
        ] {
            assert!(state.get(&other, now).is_none());
        }
    }

    #[tokio::test]
    async fn cancelling_the_leader_wakes_followers_and_allows_a_retry() {
        let cache = Cache::default();
        let mut leader = Box::pin(cache.resolve(key(1), pending()));
        let mut follower = Box::pin(cache.resolve(key(1), pending()));
        assert!(poll!(&mut leader).is_pending());
        assert!(poll!(&mut follower).is_pending());
        drop(leader);
        assert!(matches!(
            poll!(&mut follower),
            std::task::Poll::Ready(Err(_))
        ));
        assert!(lock_unpoisoned(&cache.state).in_flight.is_empty());
        let retry = cache.resolve(key(1), async { Ok(Some(redirect(60))) });
        assert!(matches!(retry.await, Ok(Some(_))));
    }

    #[tokio::test]
    async fn panicking_leader_releases_the_key() {
        let cache = Arc::new(Cache::default());
        let task_cache = cache.clone();
        let task = tokio::spawn(async move {
            task_cache
                .resolve(key(1), async { panic!("upstream panic") })
                .await
        });
        assert!(matches!(task.await, Err(error) if error.is_panic()));
        assert!(lock_unpoisoned(&cache.state).in_flight.is_empty());
    }

    #[test]
    fn negative_cache_clamps_fallback_ttl_respects_allow_fallback_and_clears_with_positives() {
        let mut state = CacheState::default();
        let now = Instant::now();

        // 1. Explicit fallback TTL clamps to default_cache_ttl_seconds.min(30).max(1).
        let cfg_300 = DirectLinkConfig::default();
        assert_eq!(fallback_negative_ttl(&cfg_300), Duration::from_secs(30));
        let cfg_zero_default = DirectLinkConfig {
            default_cache_ttl_seconds: 0,
            ..DirectLinkConfig::default()
        };
        assert_eq!(
            fallback_negative_ttl(&cfg_zero_default),
            Duration::from_secs(1)
        );
        let cfg_disabled = DirectLinkConfig {
            max_cache_ttl_seconds: 0,
            ..DirectLinkConfig::default()
        };
        assert_eq!(fallback_negative_ttl(&cfg_disabled), Duration::ZERO);

        state.insert_fallback(key(10), &cfg_300, now);
        assert!(matches!(
            state.lookup_cached(&key(10), now + Duration::from_secs(29)),
            Some(Ok(None))
        ));
        assert!(
            state
                .lookup_cached(&key(10), now + Duration::from_secs(30))
                .is_none()
        );

        // 2. Transient failure caches for 5s ONLY when allow_fallback == true.
        state.record_transient_failure(key(11), false, "Resolver request timed out".into(), now);
        assert!(state.lookup_cached(&key(11), now).is_none());

        state.record_transient_failure(key(11), true, "Resolver request timed out".into(), now);
        assert!(matches!(
            state.lookup_cached(&key(11), now + Duration::from_secs(4)),
            Some(Err(msg)) if msg == "Resolver request timed out"
        ));
        assert!(
            state
                .lookup_cached(&key(11), now + Duration::from_secs(5))
                .is_none()
        );

        // 3. `clear()` evicts both positive and negative entries simultaneously.
        state.insert(key(1), redirect(120), now);
        state.insert_fallback(key(2), &cfg_300, now);
        state.record_transient_failure(key(3), true, "down".into(), now);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.negative_entries.len(), 2);
        state.clear();
        assert!(state.entries.is_empty());
        assert!(state.negative_entries.is_empty());
    }

    #[tokio::test]
    async fn sequential_range_requests_hit_short_negative_cache_without_reblocking() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = Cache::default();
        let cfg = DirectLinkConfig {
            enabled: true,
            allow_fallback: true,
            default_cache_ttl_seconds: 15,
            max_cache_ttl_seconds: 300,
            ..Default::default()
        };
        let calls = AtomicUsize::new(0);

        // First Range request encounters a transient resolver failure -> recorded for 5s.
        let r1 = cache
            .resolve_with_config(key(77), &cfg, async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("Resolver request timed out".into())
            })
            .await;
        assert_eq!(
            r1.as_ref().err().map(String::as_str),
            Some("Resolver request timed out")
        );
        // Immediate follow-up Range request hits the 5s negative cache (0 upstream calls).
        let r2 = cache
            .resolve(key(77), async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(redirect(60)))
            })
            .await;
        assert_eq!(
            r2.as_ref().err().map(String::as_str),
            Some("Resolver request timed out")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Clearing cache immediately allows fresh resolution.
        cache.clear();
        let r3 = cache
            .resolve_with_config(key(77), &cfg, async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            })
            .await;
        assert!(matches!(r3, Ok(None)));
        let r4 = cache
            .resolve_with_config(key(77), &cfg, async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(redirect(60)))
            })
            .await;
        assert!(matches!(r4, Ok(None)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
