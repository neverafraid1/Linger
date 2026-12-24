use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use emby_core::concurrency::lock_unpoisoned;
use tokio::sync::watch;
use uuid::Uuid;

use super::{DirectLinkConfig, DirectLinkContext, DirectLinkRequestType, Redirect, ResolverResult};

const MAX_ENTRIES: usize = 2048;

pub(super) fn clamped_ttl(config: &DirectLinkConfig, ttl: Option<u64>) -> u64 {
    ttl.unwrap_or(config.default_cache_ttl_seconds)
        .min(config.max_cache_ttl_seconds)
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

#[derive(Default)]
struct CacheState {
    entries: HashMap<CacheKey, Entry>,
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

    fn purge(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires_at > now);
    }

    fn insert(&mut self, key: CacheKey, redirect: Arc<Redirect>, now: Instant) {
        let ttl = redirect.ttl_seconds;
        if ttl == 0 {
            return;
        }
        let margin = if ttl >= 60 { 15 } else { ttl / 4 };
        let lifetime = Duration::from_secs(ttl.saturating_sub(margin).max(1));
        self.purge(now);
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
}

#[derive(Default)]
pub(super) struct Cache {
    state: Mutex<CacheState>,
}

enum Lookup<'a> {
    Hit(Arc<Redirect>),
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

    // Cache lookup and leader election share one critical section. A completed
    // insertion cannot race a miss into a second POST.
    fn lookup(&self, key: CacheKey) -> Lookup<'_> {
        let mut state = lock_unpoisoned(&self.state);
        if let Some(redirect) = state.get(&key, Instant::now()) {
            return Lookup::Hit(redirect);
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
            Lookup::Hit(redirect) => Ok(Some(redirect)),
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
}
