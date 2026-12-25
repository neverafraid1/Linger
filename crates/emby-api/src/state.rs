//! Extended application state for emby-api, wrapping AppState with TranscodeManager.

use chrono::{DateTime, Utc};
use dashmap::{DashMap, mapref::entry::Entry};
pub use emby_app::http_client::{ProxyClientBuildError, ProxyHttpClientCache};
pub use emby_app::types::{BackupStatus, EMBY_COMPAT_VERSION, ServerControl, emby_date};
use emby_clouddrive::{CloudDriveConfig, CloudDriveService};
use emby_core::{
    concurrency::{
        DynamicGate, DynamicGatePermit, InflightClaimSet, InflightGuard, KeyedAsyncLocks,
        lock_unpoisoned,
    },
    config::{
        MAX_IMAGE_RENDER_CONCURRENCY, MAX_ITEM_DTO_CONCURRENCY,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY, MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES,
        default_image_render_concurrency, default_item_dto_concurrency,
        default_password_verification_concurrency, rendered_image_memory_cache_bytes,
    },
    error::{AppError, AppResult},
    state::AppState,
};
use emby_db::repo::images::MediaVersionImageTarget;
use emby_media::{strm::StrmRelayHandler, transcode::TranscodeManager};
use serde_json::Value;
use std::borrow::Cow;
use std::time::{Duration, Instant};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock},
};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tracing_subscriber::{EnvFilter, Registry, reload};
use uuid::Uuid;

const ACTIVE_SESSION_SNAPSHOT_TTL: Duration = Duration::from_secs(5);
const SESSION_CAPABILITY_CACHE_LIMIT: usize = 4096;
const PLAYBACK_ACTIVITY_CACHE_LIMIT: usize = 16_384;
/// Stale-now-playing cleanup in `main.rs` uses a 2-minute cutoff; keep an
/// active playback runtime considered live slightly past that boundary so
/// unclean client disconnects trigger DB cleanup and then let idle polling stop.
const PLAYBACK_ACTIVE_RUNTIME_TTL: Duration = Duration::from_secs(3 * 60);
pub(crate) const DEFAULT_IMAGE_DIMENSION_CACHE_LIMIT: usize = 16_384;
pub(crate) const DEFAULT_IMAGE_TARGET_CACHE_LIMIT: usize = 16_384;
const IMAGE_TARGET_CACHE_TTL: Duration = Duration::from_secs(60);
const RENDERED_IMAGE_DISK_WRITE_CONCURRENCY: usize = 8;
// Includes both active writers and renders waiting for a writer.
const RENDERED_IMAGE_DISK_WRITE_QUEUE_LIMIT: usize = 16;

const LOGIN_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOGIN_ACCOUNT_MAX_FAILURES: u32 = 5;
const LOGIN_ACCOUNT_LOCKOUT: Duration = Duration::from_secs(5 * 60);
const LOGIN_IP_MAX_FAILURES: u32 = 20;
const LOGIN_IP_LOCKOUT: Duration = Duration::from_secs(10 * 60);
const LOGIN_RATE_LIMIT_MAX_ENTRIES: usize = 16_384;

#[derive(Debug, Clone)]
struct LoginFailureWindow {
    failures: VecDeque<Instant>,
    locked_until: Option<Instant>,
    last_activity: Instant,
}

impl LoginFailureWindow {
    fn prune_before(&mut self, now: Instant, window: Duration) {
        while let Some(&oldest) = self.failures.front() {
            if now.saturating_duration_since(oldest) >= window {
                self.failures.pop_front();
            } else {
                break;
            }
        }
    }

    fn is_expired(&self, now: Instant, window: Duration) -> bool {
        self.locked_until.is_none_or(|until| until <= now)
            && self
                .failures
                .back()
                .is_none_or(|&ts| now.saturating_duration_since(ts) >= window)
    }

    fn lockout_remaining(&self, now: Instant) -> Option<Duration> {
        self.locked_until
            .filter(|&until| until > now)
            .map(|until| until.saturating_duration_since(now))
    }
}

#[derive(Default)]
struct LoginRateLimitState {
    accounts: HashMap<(std::net::IpAddr, String), LoginFailureWindow>,
    ips: HashMap<std::net::IpAddr, LoginFailureWindow>,
}

/// Bounded in-memory sliding-window brute-force limiter for public-network logins.
#[derive(Default)]
pub(crate) struct LoginRateLimiter {
    inner: StdMutex<LoginRateLimitState>,
}

impl LoginRateLimiter {
    pub(crate) fn check(&self, ip: std::net::IpAddr, account_key: &str) -> Result<(), Duration> {
        self.check_at(Instant::now(), ip, account_key)
    }

    pub(crate) fn record_failure(&self, ip: std::net::IpAddr, account_key: &str) {
        self.record_failure_at(Instant::now(), ip, account_key);
    }

    pub(crate) fn record_success(&self, ip: std::net::IpAddr, account_key: &str) {
        let mut state = lock_unpoisoned(&self.inner);
        state.accounts.remove(&(ip, account_key.to_owned()));
    }

    fn check_at(
        &self,
        now: Instant,
        ip: std::net::IpAddr,
        account_key: &str,
    ) -> Result<(), Duration> {
        let state = lock_unpoisoned(&self.inner);
        let ip_wait = state
            .ips
            .get(&ip)
            .and_then(|entry| entry.lockout_remaining(now));
        let account_wait = state
            .accounts
            .get(&(ip, account_key.to_owned()))
            .and_then(|entry| entry.lockout_remaining(now));
        match (ip_wait, account_wait) {
            (Some(a), Some(b)) => Err(a.max(b)),
            (Some(wait), None) | (None, Some(wait)) => Err(wait),
            (None, None) => Ok(()),
        }
    }

    fn record_failure_at(&self, now: Instant, ip: std::net::IpAddr, account_key: &str) {
        let mut state = lock_unpoisoned(&self.inner);
        Self::bump_bucket(
            &mut state.accounts,
            (ip, account_key.to_owned()),
            now,
            LOGIN_ACCOUNT_MAX_FAILURES,
            LOGIN_ACCOUNT_LOCKOUT,
            LOGIN_RATE_LIMIT_MAX_ENTRIES,
        );
        Self::bump_bucket(
            &mut state.ips,
            ip,
            now,
            LOGIN_IP_MAX_FAILURES,
            LOGIN_IP_LOCKOUT,
            LOGIN_RATE_LIMIT_MAX_ENTRIES,
        );
    }

    fn bump_bucket<K: Eq + std::hash::Hash + Clone>(
        map: &mut HashMap<K, LoginFailureWindow>,
        key: K,
        now: Instant,
        max_failures: u32,
        lockout: Duration,
        max_entries: usize,
    ) {
        if !map.contains_key(&key) && map.len() >= max_entries {
            map.retain(|_, entry| !entry.is_expired(now, LOGIN_RATE_LIMIT_WINDOW));
            if map.len() >= max_entries
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_activity)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        let entry = map.entry(key).or_insert_with(|| LoginFailureWindow {
            failures: VecDeque::with_capacity(max_failures as usize),
            locked_until: None,
            last_activity: now,
        });
        if entry.locked_until.is_some_and(|until| until <= now) {
            entry.locked_until = None;
        }
        entry.prune_before(now, LOGIN_RATE_LIMIT_WINDOW);
        entry.failures.push_back(now);
        entry.last_activity = now;
        if entry.failures.len() >= max_failures as usize {
            entry.locked_until = Some(now + lockout);
            entry.failures.clear();
        }
    }
}

/// A small, bounded set of image decode lanes with newest-first dispatch per
/// user and round-robin fairness between users. This keeps a fast scroll
/// responsive without permitting one client to starve everyone else's artwork
/// requests or allowing an unbounded number of full-size decodes in memory.
struct ImageRenderScheduler {
    queue: StdMutex<ImageRenderQueue>,
}

struct ImageRenderQueue {
    active: usize,
    max_concurrent: usize,
    pending: HashMap<Uuid, VecDeque<oneshot::Sender<ImageRenderPermit>>>,
    users: VecDeque<Uuid>,
}

impl ImageRenderQueue {
    fn new(max_concurrent: usize) -> Self {
        Self {
            active: 0,
            max_concurrent: max_concurrent.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY),
            pending: HashMap::new(),
            users: VecDeque::new(),
        }
    }
}

pub(crate) struct ImageRenderPermit {
    scheduler: Arc<ImageRenderScheduler>,
    armed: bool,
}

impl Drop for ImageRenderPermit {
    fn drop(&mut self) {
        if self.armed {
            self.scheduler.release();
        }
    }
}

impl ImageRenderScheduler {
    fn new(max_concurrent: usize) -> Self {
        Self {
            queue: StdMutex::new(ImageRenderQueue::new(max_concurrent)),
        }
    }

    fn set_max_concurrent(self: &Arc<Self>, limit: usize) {
        let clamped = limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY);
        let mut to_grant = Vec::new();
        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.max_concurrent = clamped;
            while queue.active < queue.max_concurrent {
                let Some(sender) = Self::pop_next_waiter(&mut queue) else {
                    break;
                };
                queue.active += 1;
                to_grant.push(sender);
            }
        }
        for sender in to_grant {
            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            if let Err(mut returned_permit) = sender.send(permit) {
                returned_permit.armed = false;
                self.release();
            }
        }
    }

    fn pop_next_waiter(queue: &mut ImageRenderQueue) -> Option<oneshot::Sender<ImageRenderPermit>> {
        while let Some(user_id) = queue.users.pop_front() {
            let Some(pending) = queue.pending.get_mut(&user_id) else {
                continue;
            };
            // Latest request wins for this user; users themselves take turns
            // through the outer deque.
            let sender = pending.pop_back();
            if pending.is_empty() {
                queue.pending.remove(&user_id);
            } else {
                queue.users.push_back(user_id);
            }
            if let Some(sender) = sender
                && !sender.is_closed()
            {
                return Some(sender);
            }
        }
        None
    }

    async fn acquire(self: &Arc<Self>, user_id: Uuid) -> AppResult<ImageRenderPermit> {
        let receiver = {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.active < queue.max_concurrent {
                queue.active += 1;
                None
            } else {
                let pending = queue.pending.entry(user_id).or_default();
                if pending.len() >= 16 {
                    pending.retain(|sender| !sender.is_closed());
                }
                let (sender, receiver) = oneshot::channel();
                let was_empty = pending.is_empty();
                pending.push_back(sender);
                if was_empty && !queue.users.contains(&user_id) {
                    queue.users.push_back(user_id);
                }
                Some(receiver)
            }
        };
        if let Some(receiver) = receiver {
            // Ownership of the active slot is transferred inside the oneshot
            // channel as an armed `ImageRenderPermit`. If this future is
            // cancelled after `send` and before `acquire` polls again, dropping
            // `receiver` automatically drops the queued permit and calls
            // `release()`, preventing permanent lane leaks.
            return receiver.await.map_err(|_| {
                AppError::InternalError("Image render scheduler stopped unexpectedly".into())
            });
        }
        Ok(ImageRenderPermit {
            scheduler: Arc::clone(self),
            armed: true,
        })
    }

    fn release(self: &Arc<Self>) {
        loop {
            let next = {
                let mut queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // If `max_concurrent` was shrunk live below `active`, release
                // this lane without handing it to a waiter until active count
                // drops back under the new limit.
                if queue.active > queue.max_concurrent {
                    queue.active = queue.active.saturating_sub(1);
                    return;
                }
                match Self::pop_next_waiter(&mut queue) {
                    Some(sender) => sender,
                    None => {
                        queue.active = queue.active.saturating_sub(1);
                        return;
                    }
                }
            };

            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            match next.send(permit) {
                Ok(()) => return,
                Err(mut returned_permit) => {
                    // The waiter disconnected in the narrow window after
                    // `is_closed()`. Disarm before dropping so `Arc` refcount
                    // is released cleanly without recursive `release()`, then
                    // continue trying the next queued waiter.
                    returned_permit.armed = false;
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedRenderedImage {
    pub(crate) bytes: bytes::Bytes,
    pub(crate) mime: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) enum SharedRenderError {
    NotFound {
        source_path: Option<std::path::PathBuf>,
    },
    InvalidData(String),
    Unavailable {
        kind: std::io::ErrorKind,
        message: String,
    },
    Failed(String),
}

pub(crate) struct RenderedImageMemoryCache {
    max_bytes: usize,
    max_entry_bytes: usize,
    lru: StdMutex<RenderedImageLru>,
}

/// Occupied slots form a doubly linked list from most to least recently used.
/// Only eviction frees a slot, so promotion never changes the index.
#[derive(Default)]
struct RenderedImageLru {
    nodes: Vec<Option<LruNode>>,
    free_slots: Vec<usize>,
    index: HashMap<String, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    current_bytes: usize,
}

struct LruNode {
    key: String,
    value: CachedRenderedImage,
    prev: Option<usize>,
    next: Option<usize>,
}

impl RenderedImageLru {
    fn detach(&mut self, slot: usize) -> Option<LruNode> {
        let node = self.nodes[slot].take()?;
        if let Some(prev) = node.prev.and_then(|i| self.nodes[i].as_mut()) {
            prev.next = node.next;
        } else {
            self.head = node.next;
        }
        if let Some(next) = node.next.and_then(|i| self.nodes[i].as_mut()) {
            next.prev = node.prev;
        } else {
            self.tail = node.prev;
        }
        Some(node)
    }

    fn push_front(&mut self, slot: usize, key: String, value: CachedRenderedImage) {
        if let Some(head) = self.head.and_then(|i| self.nodes[i].as_mut()) {
            head.prev = Some(slot);
        } else {
            self.tail = Some(slot);
        }
        self.nodes[slot] = Some(LruNode {
            key,
            value,
            prev: None,
            next: self.head,
        });
        self.head = Some(slot);
    }

    fn allocate_slot(&mut self, key: &str) -> usize {
        let slot = self.free_slots.pop().unwrap_or_else(|| {
            self.nodes.push(None);
            self.nodes.len() - 1
        });
        self.index.insert(key.to_owned(), slot);
        slot
    }

    fn pop_back(&mut self) -> Option<LruNode> {
        let slot = self.tail?;
        let node = self.detach(slot)?;
        self.index.remove(&node.key);
        self.free_slots.push(slot);
        Some(node)
    }
}

impl RenderedImageMemoryCache {
    pub(crate) fn new(max_bytes: usize, max_entry_bytes: usize) -> Self {
        Self {
            max_bytes,
            max_entry_bytes,
            lru: StdMutex::default(),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<CachedRenderedImage> {
        if self.max_bytes == 0 {
            return None;
        }
        let mut lru = lock_unpoisoned(&self.lru);
        let slot = *lru.index.get(key)?;
        if lru.head != Some(slot) {
            let node = lru.detach(slot)?;
            lru.push_front(slot, node.key, node.value);
        }
        Some(lru.nodes[slot].as_ref()?.value.clone())
    }

    pub(crate) fn insert(&self, key: String, value: CachedRenderedImage) -> bool {
        let size = value.bytes.len();
        if self.max_bytes == 0 || size > self.max_entry_bytes || size > self.max_bytes {
            return false;
        }
        let mut lru = lock_unpoisoned(&self.lru);
        let slot = if let Some(&slot) = lru.index.get(&key) {
            let Some(previous) = lru.detach(slot) else {
                return false;
            };
            lru.current_bytes -= previous.value.bytes.len();
            slot
        } else {
            lru.allocate_slot(&key)
        };
        lru.push_front(slot, key, value);
        lru.current_bytes += size;

        while lru.current_bytes > self.max_bytes
            && let Some(evicted) = lru.pop_back()
        {
            lru.current_bytes -= evicted.value.bytes.len();
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn current_bytes(&self) -> usize {
        lock_unpoisoned(&self.lru).current_bytes
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock_unpoisoned(&self.lru).index.len()
    }
}

pub(crate) struct ImageDimensionCache {
    max_entries: usize,
    inner: StdMutex<ImageDimensions>,
}

#[derive(Default)]
struct ImageDimensions {
    entries: HashMap<String, (u32, u32)>,
    order: VecDeque<String>,
}

impl ImageDimensionCache {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            inner: StdMutex::default(),
        }
    }

    pub(crate) fn get(&self, source_tag: &str) -> Option<(u32, u32)> {
        lock_unpoisoned(&self.inner)
            .entries
            .get(source_tag)
            .copied()
    }

    pub(crate) fn insert(&self, source_tag: String, dimensions: (u32, u32)) {
        if self.max_entries == 0 {
            return;
        }
        let mut cache = lock_unpoisoned(&self.inner);
        if let Some(existing) = cache.entries.get_mut(&source_tag) {
            *existing = dimensions;
            return;
        }
        if cache.entries.len() == self.max_entries
            && let Some(oldest) = cache.order.pop_front()
        {
            cache.entries.remove(&oldest);
        }
        cache.order.push_back(source_tag.clone());
        cache.entries.insert(source_tag, dimensions);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock_unpoisoned(&self.inner).entries.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImageTargetCacheKey {
    item_id: i64,
    image_type: Cow<'static, str>,
    index: i32,
}

impl ImageTargetCacheKey {
    fn new(item_id: i64, image_type: &str, index: i32) -> Self {
        let image_type = match image_type {
            "Primary" => Cow::Borrowed("Primary"),
            "Backdrop" => Cow::Borrowed("Backdrop"),
            "Logo" => Cow::Borrowed("Logo"),
            "Thumb" => Cow::Borrowed("Thumb"),
            "Banner" => Cow::Borrowed("Banner"),
            "Art" => Cow::Borrowed("Art"),
            "Disc" => Cow::Borrowed("Disc"),
            "Chapter" => Cow::Borrowed("Chapter"),
            other => Cow::Owned(other.to_owned()),
        };
        Self {
            item_id,
            image_type,
            index,
        }
    }
}

struct ImageTargetCacheEntry {
    target: Arc<MediaVersionImageTarget>,
    expires_at: Instant,
    generation: u64,
}

#[derive(Default)]
struct ImageTargetCacheState {
    epoch: u64,
    next_generation: u64,
    entries: HashMap<ImageTargetCacheKey, ImageTargetCacheEntry>,
    order: VecDeque<(ImageTargetCacheKey, u64)>,
}

/// Bounded, read-mostly in-process cache of `MediaVersionImageTarget` metadata.
/// Keeps thumbnail/poster wall bursts completely off PostgreSQL while honoring
/// immediate catalog-wide epoch invalidation and a short TTL.
pub(crate) struct ImageTargetCache {
    max_entries: usize,
    ttl: Duration,
    inner: StdRwLock<ImageTargetCacheState>,
}

impl ImageTargetCache {
    pub(crate) fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            max_entries,
            ttl,
            inner: StdRwLock::default(),
        }
    }

    pub(crate) fn get(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        epoch: u64,
    ) -> Option<Arc<MediaVersionImageTarget>> {
        self.get_at(item_id, image_type, index, epoch, Instant::now())
    }

    fn get_at(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        epoch: u64,
        now: Instant,
    ) -> Option<Arc<MediaVersionImageTarget>> {
        let key = ImageTargetCacheKey::new(item_id, image_type, index);
        let cache = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if cache.epoch != epoch {
            return None;
        }
        let entry = cache.entries.get(&key)?;
        (entry.expires_at > now).then(|| Arc::clone(&entry.target))
    }

    pub(crate) fn insert(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        target: Arc<MediaVersionImageTarget>,
        epoch: u64,
    ) {
        self.insert_at(item_id, image_type, index, target, epoch, Instant::now());
    }

    fn insert_at(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        target: Arc<MediaVersionImageTarget>,
        epoch: u64,
        now: Instant,
    ) {
        if self.max_entries == 0 {
            return;
        }
        let key = ImageTargetCacheKey::new(item_id, image_type, index);
        let mut cache = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if epoch < cache.epoch {
            return;
        }
        if epoch > cache.epoch {
            cache.entries.clear();
            cache.order.clear();
            cache.epoch = epoch;
        }
        cache.next_generation = cache.next_generation.wrapping_add(1);
        let generation = cache.next_generation;
        let expires_at = now + self.ttl;
        if let Some(existing) = cache.entries.get_mut(&key) {
            existing.target = target;
            existing.expires_at = expires_at;
            existing.generation = generation;
            cache.order.push_back((key, generation));
            Self::compact_order_if_needed(&mut cache, self.max_entries);
            return;
        }
        while cache.entries.len() >= self.max_entries {
            let Some((oldest_key, oldest_gen)) = cache.order.pop_front() else {
                cache.entries.clear();
                break;
            };
            if cache
                .entries
                .get(&oldest_key)
                .is_some_and(|entry| entry.generation == oldest_gen)
            {
                cache.entries.remove(&oldest_key);
            }
        }
        cache.order.push_back((key.clone(), generation));
        cache.entries.insert(
            key,
            ImageTargetCacheEntry {
                target,
                expires_at,
                generation,
            },
        );
        Self::compact_order_if_needed(&mut cache, self.max_entries);
    }

    fn compact_order_if_needed(cache: &mut ImageTargetCacheState, max_entries: usize) {
        if cache.order.len() > max_entries.saturating_mul(2) {
            let ImageTargetCacheState { entries, order, .. } = cache;
            order.retain(|(queued_key, queued_gen)| {
                entries
                    .get(queued_key)
                    .is_some_and(|entry| entry.generation == *queued_gen)
            });
        }
    }

    pub(crate) fn evict(&self, item_id: i64, image_type: &str, index: i32) {
        let key = ImageTargetCacheKey::new(item_id, image_type, index);
        let mut cache = self.inner.write().unwrap_or_else(|e| e.into_inner());
        cache.entries.remove(&key);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }
}

enum InflightPhase {
    Queued { waiters: usize },
    Running,
    CancelledBeforeStart,
    Succeeded,
    Failed,
}

pub(crate) struct InflightRenderJob {
    phase: StdMutex<InflightPhase>,
    cancel_notify: tokio::sync::Notify,
    result_tx: watch::Sender<Option<Result<CachedRenderedImage, SharedRenderError>>>,
}

impl InflightRenderJob {
    fn new() -> Self {
        Self {
            phase: StdMutex::new(InflightPhase::Queued { waiters: 1 }),
            cancel_notify: tokio::sync::Notify::new(),
            result_tx: watch::channel(None).0,
        }
    }

    fn try_join(&self) -> bool {
        match &mut *lock_unpoisoned(&self.phase) {
            InflightPhase::Queued { waiters } => {
                *waiters += 1;
                true
            }
            InflightPhase::Running | InflightPhase::Succeeded => true,
            // A retry can arrive before the failed task drops its entry guard.
            InflightPhase::CancelledBeforeStart | InflightPhase::Failed => false,
        }
    }

    pub(crate) async fn wait_until_cancelled(&self) {
        // Register before checking the phase so notify_waiters cannot race the await.
        let notified = self.cancel_notify.notified();
        if matches!(
            *lock_unpoisoned(&self.phase),
            InflightPhase::CancelledBeforeStart
        ) {
            return;
        }
        notified.await;
    }

    pub(crate) fn begin_running(&self) -> bool {
        let mut phase = lock_unpoisoned(&self.phase);
        if !matches!(*phase, InflightPhase::Queued { .. }) {
            return false;
        }
        *phase = InflightPhase::Running;
        true
    }

    pub(crate) fn finish(&self, outcome: Result<CachedRenderedImage, SharedRenderError>) {
        let mut phase = lock_unpoisoned(&self.phase);
        if !matches!(
            *phase,
            InflightPhase::Queued { .. } | InflightPhase::Running
        ) {
            return;
        }
        *phase = if outcome.is_ok() {
            InflightPhase::Succeeded
        } else {
            InflightPhase::Failed
        };
        self.result_tx.send_replace(Some(outcome));
    }

    pub(crate) async fn wait_result(&self) -> Result<CachedRenderedImage, SharedRenderError> {
        let mut rx = self.result_tx.subscribe();
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|result| (*result).clone())
            .unwrap_or_else(|| {
                Err(SharedRenderError::Failed(
                    "Image render task stopped".into(),
                ))
            })
    }
}

/// Each HTTP request owns a waiter. Losing the last waiter cancels only queued jobs.
pub(crate) struct InflightWaiterGuard {
    key: String,
    job: Arc<InflightRenderJob>,
    map: Arc<DashMap<String, Arc<InflightRenderJob>>>,
}

impl Drop for InflightWaiterGuard {
    fn drop(&mut self) {
        {
            let mut phase = lock_unpoisoned(&self.job.phase);
            let InflightPhase::Queued { waiters } = &mut *phase else {
                return;
            };
            *waiters -= 1;
            if *waiters != 0 {
                return;
            }
            *phase = InflightPhase::CancelledBeforeStart;
        }
        self.map
            .remove_if(&self.key, |_, existing| Arc::ptr_eq(existing, &self.job));
        self.job.cancel_notify.notify_waiters();
    }
}

/// The render task owns the entry through publication and the disk write.
pub(crate) struct InflightEntryGuard {
    key: String,
    job: Arc<InflightRenderJob>,
    map: Arc<DashMap<String, Arc<InflightRenderJob>>>,
}

impl Drop for InflightEntryGuard {
    fn drop(&mut self) {
        self.map
            .remove_if(&self.key, |_, existing| Arc::ptr_eq(existing, &self.job));
        let mut phase = lock_unpoisoned(&self.job.phase);
        if matches!(
            *phase,
            InflightPhase::Queued { .. } | InflightPhase::Running
        ) {
            *phase = InflightPhase::Failed;
            let error = SharedRenderError::Failed("Image render task aborted".into());
            self.job.result_tx.send_replace(Some(Err(error)));
        }
    }
}

pub(crate) enum InflightRenderJoin {
    Leader {
        job: Arc<InflightRenderJob>,
        waiter: InflightWaiterGuard,
        entry: InflightEntryGuard,
    },
    Follower {
        job: Arc<InflightRenderJob>,
        waiter: InflightWaiterGuard,
    },
}

impl InflightRenderJoin {
    fn join_or_start(map: &Arc<DashMap<String, Arc<InflightRenderJob>>>, key: String) -> Self {
        let (job, entry) = loop {
            // Release the shard before taking the phase lock, even on a cancelled job.
            let job = match map.entry(key.clone()) {
                Entry::Vacant(vacant) => {
                    let job = Arc::new(InflightRenderJob::new());
                    vacant.insert(Arc::clone(&job));
                    let entry = InflightEntryGuard {
                        key: key.clone(),
                        job: Arc::clone(&job),
                        map: Arc::clone(map),
                    };
                    break (job, Some(entry));
                }
                Entry::Occupied(occupied) => Arc::clone(occupied.get()),
            };
            if job.try_join() {
                break (job, None);
            }
            // Cancellation or failure may still be removing this job.
            map.remove_if(&key, |_, existing| Arc::ptr_eq(existing, &job));
        };
        let waiter = InflightWaiterGuard {
            key,
            job: Arc::clone(&job),
            map: Arc::clone(map),
        };
        match entry {
            Some(entry) => Self::Leader { job, waiter, entry },
            None => Self::Follower { job, waiter },
        }
    }
}

pub type LogFilterHandle = reload::Handle<EnvFilter, Registry>;

pub fn normalize_log_level(value: &str) -> Result<&'static str, &'static str> {
    match value.trim().to_ascii_uppercase().as_str() {
        "ERROR" => Ok("error"),
        "WARN" | "WARNING" => Ok("warn"),
        "INFO" => Ok("info"),
        "DEBUG" => Ok("debug"),
        "TRACE" => Ok("trace"),
        _ => Err("LogLevel must be ERROR, WARN, INFO, DEBUG, or TRACE"),
    }
}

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
    fn invalidate(&self) {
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
struct ActiveSessionSnapshot {
    generation: u64,
    refreshed_at: Option<Instant>,
    sessions: Vec<emby_db::models::SessionRow>,
}

impl ActiveSessionSnapshot {
    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
            && self
                .refreshed_at
                .is_some_and(|at| at.elapsed() < ACTIVE_SESSION_SNAPSHOT_TTL)
    }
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

pub(crate) fn hash_id_list(ids: &[i64]) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for id in ids {
        digest.update(id.to_be_bytes());
    }
    hex::encode(digest.finalize())
}

pub(crate) fn hash_sorted_id_list(ids: &[i64]) -> String {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    hash_id_list(&sorted)
}

/// A full library scan requested by an API operation that must not detach
/// from its HTTP lifecycle. The server binary owns the scanner, while the API
/// awaits this completion channel before importing source metadata.
#[derive(Debug)]
pub struct LibraryScanRequest {
    pub library_id: i64,
    pub skip_enrichment: bool,
    pub completion: oneshot::Sender<Result<(), String>>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchSortFlags {
    pub enable_chinese_search: bool,
    pub enable_pinyin_sort: bool,
}

/// Extended state used by all emby-api route handlers.
/// Wraps the core AppState and adds the TranscodeManager.
#[derive(Clone)]
pub struct ApiState {
    /// Core application state (DB, config, sessions, etc.)
    pub inner: AppState,
    /// Transcode manager for FFmpeg operations
    pub transcode_manager: Arc<TranscodeManager>,
    /// Process-wide HTTP client for remote STRM relay.  Reqwest clients own
    /// their connection pool, so rebuilding one per Range request prevents
    /// keep-alive and TLS reuse during seeking.
    pub strm_relay: StrmRelayHandler,
    /// Built-in CloudDrive2 integration service (gRPC-Web client, change
    /// monitor status, and playback prefetch coordinator).
    pub clouddrive: Arc<CloudDriveService>,
    /// Shared resolver configuration, redirect cache and recent resolution logs.
    pub direct_link: Arc<emby_app::direct_link::DirectLinkService>,
    /// Keep concurrent admin updates in the same order in the database and in memory.
    pub(crate) direct_link_config_update_lock: Arc<Mutex<()>>,
    pub posterizarr: Arc<emby_app::posterizarr::PosterizarrService>,
    pub(crate) posterizarr_config_update_lock: Arc<Mutex<()>>,
    /// Built-in Emby-compatible Webhook configuration cache, test sender, and
    /// recent delivery log.
    pub webhooks: Arc<crate::webhooks::WebhookService>,
    /// Shared Trakt & DuckLog OAuth/scrobble/sync state (shared with dispatcher
    /// and scheduled tasks).
    pub scrobble: Arc<crate::scrobble::ScrobbleState>,
    /// Shared Playback Reporting runtime configuration & serialized settings handle.
    pub playback_reporting: Arc<crate::playback_reporting::PlaybackReportingState>,
    /// Optional process-control channel installed by the server binary.
    /// Test routers and embedded callers deliberately leave this unset.
    server_control_tx: Option<watch::Sender<ServerControl>>,
    /// Runtime-reloadable tracing filter installed by the server binary.
    log_filter: Option<LogFilterHandle>,
    /// Optional bridge to the server-owned, serialized library scanner.
    /// Embedded/test routers can omit it and receive a clear validation error
    /// from operations that require a synchronous scan.
    library_scan_tx: Option<mpsc::Sender<LibraryScanRequest>>,
    active_session_snapshot: Arc<Mutex<ActiveSessionSnapshot>>,
    pub(crate) session_updates: Arc<SessionUpdates>,
    /// Coalesces concurrent on-demand probes for the same media item.
    media_info_probe_locks: Arc<KeyedAsyncLocks<String>>,
    /// Items that have already been handed to the background probe queue.
    /// RAII guards automatically release claims on cancellation or panic.
    media_info_probe_pending: Arc<InflightClaimSet<i64>>,
    /// Administrator actions acknowledge before their scraper/download worker
    /// completes. RAII guards keep one worker per target without leaking claims.
    metadata_refresh_pending: Arc<InflightClaimSet<i64>>,
    remote_image_download_pending: Arc<InflightClaimSet<String>>,
    rendered_image_memory_cache: Arc<RenderedImageMemoryCache>,
    image_dimension_cache: Arc<ImageDimensionCache>,
    image_target_cache: Arc<ImageTargetCache>,
    inflight_renders: Arc<DashMap<String, Arc<InflightRenderJob>>>,
    rendered_image_disk_write_semaphore: Arc<tokio::sync::Semaphore>,
    rendered_image_disk_write_queue_semaphore: Arc<tokio::sync::Semaphore>,
    /// Collapses concurrent expensive shared media-read cache misses, such as
    /// the title-prefix index built during a burst of client logins.
    media_read_cache_locks: Arc<KeyedAsyncLocks<String>>,
    /// Collapses concurrent extraction requests for the same cached subtitle
    /// or attachment. This avoids launching multiple FFmpeg processes for a
    /// single cache miss.
    media_extraction_locks: Arc<KeyedAsyncLocks<String>>,
    /// Coalesces repeated admin requests to download the same artwork before
    /// they race to overwrite one image row and cache file.
    remote_image_download_locks: Arc<KeyedAsyncLocks<String>>,
    /// Serializes playback lifecycle transitions (Start/Progress/Stop) per
    /// session so delayed Stop requests cannot race with a newly started item
    /// and clear its runtime cache or database `now_playing_item_id`.
    playback_lifecycle_locks: Arc<KeyedAsyncLocks<String>>,
    /// Serializes updates to a session's capability JSON. Playback reports
    /// carry a partial player state, so concurrent read-modify-write updates
    /// must not discard queue or remote-control fields.
    session_runtime_locks: Arc<KeyedAsyncLocks<String>>,
    /// A session's capabilities change rarely, while playback clients can
    /// repeat identical state on every heartbeat. Keep the current JSON in
    /// a sharded map so concurrent sessions do not serialize on one mutex.
    session_capabilities: Arc<DashMap<String, Value>>,
    /// Bounded per-session cache of the active item's runtime ticks so high-
    /// frequency playback heartbeats do not re-query PostgreSQL for duration.
    playback_runtimes: Arc<DashMap<String, PlaybackSessionRuntime>>,
    /// Gives newly visible artwork priority within one user's scrolling burst
    /// while preserving a small bounded set of decode lanes for the whole
    /// server.
    image_render_scheduler: Arc<ImageRenderScheduler>,
    /// Remote artwork is an administrative/background path. Bound network
    /// reads and cache writes so a bulk metadata action cannot crowd out
    /// playback-facing work or create an unbounded upstream burst.
    remote_image_download_semaphore: Arc<tokio::sync::Semaphore>,
    /// Limits auxiliary FFmpeg work (subtitle and attachment extraction) so
    /// bursts of metadata requests cannot compete with active playback.
    media_extraction_semaphore: Arc<tokio::sync::Semaphore>,
    /// Manual refresh is an asynchronous administrative operation. Keep the
    /// number of whole refresh trees bounded across requests, not just the
    /// per-series fan-out within one request.
    metadata_refresh_semaphore: Arc<tokio::sync::Semaphore>,
    /// Bounds CPU-bound Argon2 work so authentication bursts do not occupy
    /// every Tokio worker that serves media APIs. Dynamically resizable live.
    password_verification_gate: Arc<DynamicGate>,
    /// Bounds CPU-heavy JSON decoding used to materialize large item pages.
    /// Wide `Fields=MediaStreams` queries can otherwise keep every async
    /// worker busy during a concurrent library browse. Dynamically resizable live.
    item_dto_gate: Arc<DynamicGate>,
    /// Reuses the connection pool for remote artwork and rebuilds it only
    /// when an administrator changes the configured HTTP proxy.
    image_http_client: Arc<ProxyHttpClientCache>,
    /// FFmpeg's encoder inventory is fixed for the lifetime of the container.
    /// Cache it after the first administrator opens the encoding page instead
    /// of spawning FFmpeg for each codec definition request.
    pub(crate) video_codec_info: Arc<tokio::sync::OnceCell<Vec<Value>>>,
    /// Cached per-codec software encoder parameters (`V-E-libx264` / `V-E-libx265`)
    /// tagged with `AppState::global_cache_epoch()` so HLS playlist refreshes avoid
    /// hitting PostgreSQL while full cache invalidations (e.g. backup restore) clear them.
    pub(crate) software_encoder_settings:
        Arc<DashMap<&'static str, (u64, crate::routes::encoding::SoftwareEncoderSettings)>>,
    /// A complete Emby migration can scan many files and download many cached
    /// images. Only one request may perform that work at a time.
    emby_migration_semaphore: Arc<tokio::sync::Semaphore>,
    /// Full archive generation and recovery are filesystem and database-wide
    /// operations and therefore run one at a time.
    pub(crate) backup_operation: Arc<StdMutex<BackupStatus>>,
    /// Sliding-window login brute-force limiter for public-network clients.
    pub(crate) login_rate_limiter: Arc<LoginRateLimiter>,
}

impl ApiState {
    pub(crate) async fn search_sort_flags(&self) -> SearchSortFlags {
        let config = self.runtime_config.read().await;
        SearchSortFlags {
            enable_chinese_search: config.enhancements.enable_chinese_search,
            enable_pinyin_sort: config.enhancements.enable_pinyin_sort,
        }
    }

    pub fn new(inner: AppState, transcode_manager: Arc<TranscodeManager>) -> Self {
        Self {
            inner,
            transcode_manager,
            strm_relay: StrmRelayHandler::new(),
            clouddrive: CloudDriveService::new(CloudDriveConfig::default()),
            direct_link: Arc::new(emby_app::direct_link::DirectLinkService::new()),
            direct_link_config_update_lock: Arc::default(),
            posterizarr: Arc::default(),
            posterizarr_config_update_lock: Arc::default(),
            webhooks: Arc::new(crate::webhooks::WebhookService::new()),
            scrobble: Arc::new(crate::scrobble::ScrobbleState::new()),
            playback_reporting: Arc::new(
                crate::playback_reporting::PlaybackReportingState::default(),
            ),
            server_control_tx: None,
            log_filter: None,
            library_scan_tx: None,
            active_session_snapshot: Arc::new(Mutex::new(ActiveSessionSnapshot::default())),
            session_updates: Arc::default(),
            media_info_probe_locks: Arc::new(KeyedAsyncLocks::default()),
            media_info_probe_pending: Arc::new(InflightClaimSet::new()),
            metadata_refresh_pending: Arc::new(InflightClaimSet::new()),
            remote_image_download_pending: Arc::new(InflightClaimSet::new()),
            rendered_image_memory_cache: Arc::new(RenderedImageMemoryCache::new(
                rendered_image_memory_cache_bytes(),
                MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES,
            )),
            image_dimension_cache: Arc::new(ImageDimensionCache::new(
                DEFAULT_IMAGE_DIMENSION_CACHE_LIMIT,
            )),
            image_target_cache: Arc::new(ImageTargetCache::new(
                DEFAULT_IMAGE_TARGET_CACHE_LIMIT,
                IMAGE_TARGET_CACHE_TTL,
            )),
            inflight_renders: Arc::new(DashMap::new()),
            rendered_image_disk_write_semaphore: Arc::new(tokio::sync::Semaphore::new(
                RENDERED_IMAGE_DISK_WRITE_CONCURRENCY,
            )),
            rendered_image_disk_write_queue_semaphore: Arc::new(tokio::sync::Semaphore::new(
                RENDERED_IMAGE_DISK_WRITE_QUEUE_LIMIT,
            )),
            media_read_cache_locks: Arc::new(KeyedAsyncLocks::default()),
            media_extraction_locks: Arc::new(KeyedAsyncLocks::default()),
            remote_image_download_locks: Arc::new(KeyedAsyncLocks::default()),
            playback_lifecycle_locks: Arc::new(KeyedAsyncLocks::default()),
            session_runtime_locks: Arc::new(KeyedAsyncLocks::default()),
            session_capabilities: Arc::new(DashMap::new()),
            playback_runtimes: Arc::new(DashMap::new()),
            image_render_scheduler: Arc::new(ImageRenderScheduler::new(
                default_image_render_concurrency(),
            )),
            remote_image_download_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            media_extraction_semaphore: Arc::new(tokio::sync::Semaphore::new(
                std::thread::available_parallelism()
                    .map(|parallelism| parallelism.get().clamp(1, 4))
                    .unwrap_or(1),
            )),
            metadata_refresh_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
            password_verification_gate: Arc::new(DynamicGate::new(
                default_password_verification_concurrency(),
            )),
            item_dto_gate: Arc::new(DynamicGate::new(default_item_dto_concurrency())),
            image_http_client: Arc::new(ProxyHttpClientCache::new()),
            video_codec_info: Arc::new(tokio::sync::OnceCell::new()),
            software_encoder_settings: Arc::new(DashMap::new()),
            emby_migration_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            backup_operation: Arc::new(StdMutex::new(BackupStatus::default())),
            login_rate_limiter: Arc::new(LoginRateLimiter::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_rendered_image_memory_cache_budget(mut self, max_bytes: usize) -> Self {
        self.rendered_image_memory_cache = Arc::new(RenderedImageMemoryCache::new(
            max_bytes,
            MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES,
        ));
        self
    }

    pub fn with_server_control(mut self, tx: watch::Sender<ServerControl>) -> Self {
        self.server_control_tx = Some(tx);
        self
    }

    pub fn with_log_filter(mut self, log_filter: LogFilterHandle) -> Self {
        self.log_filter = Some(log_filter);
        self
    }

    pub fn with_library_scan_sender(mut self, tx: mpsc::Sender<LibraryScanRequest>) -> Self {
        self.library_scan_tx = Some(tx);
        self
    }

    pub fn with_clouddrive(mut self, clouddrive: Arc<CloudDriveService>) -> Self {
        self.clouddrive = clouddrive;
        self
    }

    pub fn with_scrobble(mut self, scrobble: Arc<crate::scrobble::ScrobbleState>) -> Self {
        self.scrobble = scrobble;
        self
    }

    pub fn with_playback_reporting(
        mut self,
        playback_reporting: Arc<crate::playback_reporting::PlaybackReportingState>,
    ) -> Self {
        self.playback_reporting = playback_reporting;
        self
    }

    pub(crate) fn try_begin_emby_migration(&self) -> AppResult<tokio::sync::OwnedSemaphorePermit> {
        self.emby_migration_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::ValidationError("An Emby migration is already running".into()))
    }

    pub fn validate_log_level(&self, value: &str) -> Result<&'static str, String> {
        let level = normalize_log_level(value).map_err(str::to_string)?;
        if self.log_filter.is_none() {
            return Err("Runtime log filtering is unavailable".into());
        }
        Ok(level)
    }

    pub fn set_log_level(&self, value: &str) -> Result<&'static str, String> {
        let level = self.validate_log_level(value)?;
        let Some(filter) = &self.log_filter else {
            return Err("Runtime log filtering is unavailable".into());
        };
        filter
            .reload(EnvFilter::new(level))
            .map_err(|error| format!("Cannot update log level: {error}"))?;
        Ok(level)
    }

    pub fn can_control_server(&self) -> bool {
        self.server_control_tx.is_some()
    }

    /// Requests a process action from the hosting server.
    ///
    /// The watch sender remains valid even if no web handler is currently
    /// awaiting a request, so a successfully installed channel is enough to
    /// accept the command exactly once for the current server lifecycle.
    pub fn request_server_control(&self, action: ServerControl) -> bool {
        let Some(tx) = &self.server_control_tx else {
            return false;
        };
        tx.send_replace(action);
        true
    }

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

    pub(crate) fn media_info_probe_lock(&self, item_id: i64) -> Arc<Mutex<()>> {
        self.media_info_probe_locks.lock_for(item_id.to_string())
    }

    pub(crate) fn try_claim_media_info_probe(&self, item_id: i64) -> Option<InflightGuard<i64>> {
        self.media_info_probe_pending.try_claim(item_id)
    }

    pub(crate) fn try_claim_metadata_refresh(&self, item_id: i64) -> Option<InflightGuard<i64>> {
        self.metadata_refresh_pending.try_claim(item_id)
    }

    pub(crate) fn try_claim_remote_image_download(
        &self,
        key: String,
    ) -> Option<InflightGuard<String>> {
        self.remote_image_download_pending.try_claim(key)
    }

    pub(crate) fn get_cached_rendered_image(
        &self,
        canonical_key: &str,
    ) -> Option<CachedRenderedImage> {
        self.rendered_image_memory_cache.get(canonical_key)
    }

    pub(crate) fn insert_cached_rendered_image(
        &self,
        canonical_key: String,
        image: CachedRenderedImage,
    ) -> bool {
        self.rendered_image_memory_cache
            .insert(canonical_key, image)
    }

    pub(crate) fn cached_image_dimensions(&self, source_tag: &str) -> Option<(u32, u32)> {
        self.image_dimension_cache.get(source_tag)
    }

    pub(crate) fn cache_image_dimensions(&self, source_tag: String, dimensions: (u32, u32)) {
        self.image_dimension_cache.insert(source_tag, dimensions);
    }

    pub(crate) fn cached_media_version_image_target(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        epoch: u64,
    ) -> Option<Arc<MediaVersionImageTarget>> {
        self.image_target_cache
            .get(item_id, image_type, index, epoch)
    }

    pub(crate) fn cache_media_version_image_target(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        target: Arc<MediaVersionImageTarget>,
        epoch: u64,
    ) {
        self.image_target_cache
            .insert(item_id, image_type, index, target, epoch);
    }

    pub(crate) fn evict_cached_media_version_image_target(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
    ) {
        self.image_target_cache.evict(item_id, image_type, index);
    }

    pub(crate) fn join_or_start_inflight_render(
        &self,
        canonical_key: String,
    ) -> InflightRenderJoin {
        InflightRenderJoin::join_or_start(&self.inflight_renders, canonical_key)
    }

    #[cfg(test)]
    pub(crate) fn inflight_render_queued_waiters(&self, key: &str) -> Option<usize> {
        let job = self.inflight_renders.get(key)?.clone();
        Some(match *lock_unpoisoned(&job.phase) {
            InflightPhase::Queued { waiters } => waiters,
            _ => 0,
        })
    }

    pub(crate) fn try_acquire_rendered_image_disk_write_queue_permit(
        &self,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.rendered_image_disk_write_queue_semaphore
            .clone()
            .try_acquire_owned()
            .ok()
    }

    pub(crate) async fn acquire_rendered_image_disk_write_permit(
        &self,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.rendered_image_disk_write_semaphore
            .clone()
            .acquire_owned()
            .await
            .ok()
    }

    pub(crate) fn media_read_cache_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_read_cache_locks.lock_for(cache_key)
    }

    pub(crate) async fn get_or_compute_media_read_json<F, Fut>(
        &self,
        cache_key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if let Some(value) = self.cached_media_read_json(cache_key).await {
            return Ok(value);
        }
        let cache_lock = self.media_read_cache_lock(cache_key.to_owned());
        let _guard = cache_lock.lock().await;
        if let Some(value) = self.cached_media_read_json(cache_key).await {
            return Ok(value);
        }
        let epoch = self.media_read_cache_epoch();
        let value = compute().await?;
        self.cache_media_read_json_if_current(cache_key, &value, ttl, epoch)
            .await;
        Ok(value)
    }

    pub(crate) async fn get_or_compute_user_media_read_json<F, Fut>(
        &self,
        user_id: Uuid,
        cache_key: &str,
        ttl: Duration,
        compute: F,
    ) -> AppResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = AppResult<Value>>,
    {
        if let Some(value) = self.cached_user_media_read_json(user_id, cache_key).await {
            return Ok(value);
        }
        let cache_lock = self.media_read_cache_lock(format!("user:{user_id}:{cache_key}"));
        let _guard = cache_lock.lock().await;
        if let Some(value) = self.cached_user_media_read_json(user_id, cache_key).await {
            return Ok(value);
        }
        let epoch = self.user_media_read_cache_epoch(user_id);
        let value = compute().await?;
        self.cache_user_media_read_json_if_current(user_id, cache_key, &value, ttl, epoch)
            .await;
        Ok(value)
    }

    pub(crate) fn media_extraction_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.media_extraction_locks.lock_for(cache_key)
    }

    pub(crate) fn remote_image_download_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.remote_image_download_locks.lock_for(cache_key)
    }

    pub(crate) async fn acquire_metadata_refresh_permit(
        &self,
    ) -> AppResult<tokio::sync::OwnedSemaphorePermit> {
        self.metadata_refresh_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AppError::ServiceUnavailable("元数据刷新队列暂不可用".into()))
    }

    pub(crate) fn playback_lifecycle_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.playback_lifecycle_locks
            .lock_for(session_id.to_string())
    }

    pub(crate) fn session_runtime_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.session_runtime_locks.lock_for(session_id.to_string())
    }

    pub(crate) fn cached_session_capabilities(&self, session_id: &str) -> Option<Value> {
        self.session_capabilities
            .get(session_id)
            .map(|entry| entry.value().clone())
    }

    pub(crate) fn cache_session_capabilities(&self, session_id: &str, capabilities: Value) {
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

    fn has_active_playback_at(&self, now: Instant) -> bool {
        !self.transcode_manager.active_tasks.is_empty()
            || self.playback_runtimes.iter().any(|entry| {
                let runtime = entry.value();
                runtime.active.is_some()
                    && now.saturating_duration_since(runtime.cached_at)
                        < PLAYBACK_ACTIVE_RUNTIME_TTL
            })
    }

    pub(crate) async fn acquire_image_render_permit(&self) -> AppResult<ImageRenderPermit> {
        self.image_render_scheduler.acquire(Uuid::nil()).await
    }

    pub(crate) async fn acquire_image_render_permit_for_user(
        &self,
        user_id: Uuid,
    ) -> AppResult<ImageRenderPermit> {
        self.image_render_scheduler.acquire(user_id).await
    }

    pub(crate) async fn acquire_remote_image_download_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.remote_image_download_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("远程图片下载并发队列暂不可用".into()))
    }

    pub(crate) async fn acquire_media_extraction_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.media_extraction_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("媒体提取并发队列暂不可用".into()))
    }

    pub fn set_image_render_concurrency(&self, limit: usize) {
        self.image_render_scheduler
            .set_max_concurrent(limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY));
    }

    pub fn set_item_dto_concurrency(&self, limit: usize) {
        self.item_dto_gate
            .set_limit(limit.clamp(1, MAX_ITEM_DTO_CONCURRENCY));
    }

    pub fn set_password_verification_concurrency(&self, limit: usize) {
        self.password_verification_gate
            .set_limit(limit.clamp(1, MAX_PASSWORD_VERIFICATION_CONCURRENCY));
    }

    pub(crate) async fn acquire_password_verification_permit(
        &self,
    ) -> AppResult<DynamicGatePermit> {
        Ok(self.password_verification_gate.acquire().await)
    }

    pub(crate) async fn acquire_item_dto_permit(&self) -> AppResult<DynamicGatePermit> {
        Ok(self.item_dto_gate.acquire().await)
    }

    pub(crate) async fn image_http_client(&self) -> AppResult<reqwest::Client> {
        // Redirects are followed by the image route only after every target
        // has passed the same SSRF checks as the original URL.
        self.image_http_client
            .get_or_build(&self.inner, |builder| {
                builder
                    .timeout(Duration::from_secs(60))
                    .redirect(reqwest::redirect::Policy::none())
            })
            .await
            .map_err(Into::into)
    }
}

impl std::ops::Deref for ApiState {
    type Target = AppState;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CachedRenderedImage, ImageDimensionCache, ImageRenderScheduler, InflightRenderJoin,
        KeyedAsyncLocks, RenderedImageMemoryCache, SharedRenderError, normalize_log_level,
    };
    use dashmap::DashMap;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;
    use uuid::Uuid;

    fn rendered_image(size: usize) -> CachedRenderedImage {
        CachedRenderedImage {
            bytes: bytes::Bytes::from(vec![0; size]),
            mime: "image/jpeg",
        }
    }

    #[test]
    fn rendered_image_memory_cache_enforces_byte_budget_lru_order_entry_cap_and_zero_disable() {
        let cache = RenderedImageMemoryCache::new(100, 60);
        let a = rendered_image(40);
        assert!(cache.insert("a".into(), a.clone()));
        assert!(cache.insert("b".into(), rendered_image(40)));
        let hit = cache.get("a").unwrap();
        assert_eq!(hit.bytes.as_ptr(), a.bytes.as_ptr());
        assert!(cache.insert("c".into(), rendered_image(40)));
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.current_bytes(), 80);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("a"), Some(a.clone()));
        assert!(cache.get("c").is_some());

        assert!(!cache.insert("big".into(), rendered_image(61)));
        assert_eq!(cache.get("a"), Some(a));
        assert!(cache.get("c").is_some());
        assert_eq!(cache.current_bytes(), 80);

        // Replacing the older key promotes it and charges only its new size.
        assert!(cache.insert("a".into(), rendered_image(60)));
        assert_eq!(cache.current_bytes(), 100);
        assert!(cache.insert("d".into(), rendered_image(10)));
        assert_eq!(cache.get("c"), None);
        assert_eq!(cache.get("a"), Some(rendered_image(60)));
        assert_eq!(cache.current_bytes(), 70);
        assert_eq!(cache.len(), 2);

        // Reuse a freed slot, then evict multiple entries in one insertion.
        assert!(cache.insert("e".into(), rendered_image(30)));
        assert!(cache.insert("f".into(), rendered_image(60)));
        assert_eq!(cache.current_bytes(), 90);
        assert_eq!(cache.len(), 2);
        assert!(cache.get("e").is_some());
        assert!(cache.get("f").is_some());

        let small = RenderedImageMemoryCache::new(10, 60);
        assert!(small.insert("a".into(), rendered_image(10)));
        assert!(!small.insert("a".into(), rendered_image(11)));
        assert_eq!(small.get("a"), Some(rendered_image(10)));

        let disabled = RenderedImageMemoryCache::new(0, 512 * 1024);
        assert!(!disabled.insert("a".into(), rendered_image(1)));
        assert_eq!(disabled.len(), 0);
    }

    #[test]
    fn image_dimension_cache_bounds_entries_and_returns_cached_dimensions() {
        let cache = ImageDimensionCache::new(2);
        cache.insert("tag1".into(), (100, 150));
        cache.insert("tag2".into(), (200, 300));
        cache.insert("tag1".into(), (120, 180));
        assert_eq!(cache.get("tag1"), Some((120, 180)));
        cache.insert("tag3".into(), (300, 450));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("tag1"), None);
        assert_eq!(cache.get("tag2"), Some((200, 300)));
        assert_eq!(cache.get("tag3"), Some((300, 450)));

        let disabled = ImageDimensionCache::new(0);
        disabled.insert("tag1".into(), (100, 150));
        assert_eq!(disabled.len(), 0);
    }

    #[tokio::test]
    async fn inflight_render_cancels_only_when_all_queued_waiters_drop_and_completes_once_running()
    {
        let inflight_renders = Arc::new(DashMap::new());
        let join = |key: &str| InflightRenderJoin::join_or_start(&inflight_renders, key.to_owned());
        let leader = |key: &str| {
            let InflightRenderJoin::Leader { job, waiter, entry } = join(key) else {
                panic!("expected a leader for {key}");
            };
            (job, waiter, entry)
        };
        let follower = |key: &str| {
            let InflightRenderJoin::Follower { job, waiter } = join(key) else {
                panic!("expected a follower for {key}");
            };
            (job, waiter)
        };
        let limit = Duration::from_secs(1);

        let (job, waiter, entry) = leader("key1");
        let (shared, other) = follower("key1");
        assert!(Arc::ptr_eq(&job, &shared));
        drop(waiter);
        assert!(job.begin_running());
        job.finish(Ok(rendered_image(10)));
        assert_eq!(
            timeout(limit, shared.wait_result()).await.unwrap().unwrap(),
            rendered_image(10)
        );
        drop(other);
        drop(entry);

        let (job, waiter, entry) = leader("key2");
        let (_, other) = follower("key2");
        drop(waiter);
        let mut cancelled = Box::pin(job.wait_until_cancelled());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(other);
        timeout(limit, cancelled).await.unwrap();
        timeout(limit, job.wait_until_cancelled()).await.unwrap();
        assert!(!job.begin_running());
        assert!(!inflight_renders.contains_key("key2"));
        // Recreate the window between marking a job cancelled and removing its entry.
        inflight_renders.insert("key2".into(), Arc::clone(&job));
        let (replacement, new_waiter, new_entry) = leader("key2");
        assert!(!Arc::ptr_eq(&job, &replacement));
        drop(entry);
        assert!(inflight_renders.contains_key("key2"));
        drop(new_waiter);
        drop(new_entry);

        let (job, waiter, entry) = leader("key3");
        assert!(job.begin_running());
        assert!(!job.begin_running());
        drop(waiter);
        assert!(inflight_renders.contains_key("key3"));
        job.finish(Ok(rendered_image(20)));
        job.finish(Err(SharedRenderError::Failed("late result".into())));
        assert_eq!(
            timeout(limit, job.wait_result()).await.unwrap().unwrap(),
            rendered_image(20)
        );
        drop(entry);
        assert!(!inflight_renders.contains_key("key3"));

        for running in [false, true] {
            let (job, _waiter, entry) = leader("aborted");
            let (shared, _other) = follower("aborted");
            let mut result = Box::pin(shared.wait_result());
            if running {
                assert!(job.begin_running());
                assert!(result.as_mut().poll(&mut cx).is_pending());
            }
            drop(entry);
            assert!(matches!(
                timeout(limit, result).await.unwrap(),
                Err(SharedRenderError::Failed(message)) if message == "Image render task aborted"
            ));
            assert!(!inflight_renders.contains_key("aborted"));
        }
    }

    #[test]
    fn session_events_coalesce_and_only_one_publisher_owns_refreshes() {
        let updates = super::SessionUpdates::default();
        updates.invalidate();
        let (first, worker) = updates.subscribe();
        let mut changes = worker.unwrap();
        let snapshot = super::ActiveSessionSnapshot {
            generation: 1,
            refreshed_at: Some(std::time::Instant::now()),
            ..Default::default()
        };
        assert!(snapshot.is_current(*changes.borrow()));
        let (second, duplicate) = updates.subscribe();
        assert!(duplicate.is_none());
        for _ in 0..100 {
            updates.invalidate();
        }
        assert!(changes.has_changed().unwrap());
        assert!(!snapshot.is_current(*changes.borrow()));
        assert_eq!(*changes.borrow_and_update(), 101);
        assert!(!changes.has_changed().unwrap());
        drop(first);
        assert!(!updates.retire_if_idle());
        drop(second);
        assert!(updates.retire_if_idle());
        assert!(updates.subscribe().1.is_some());
    }

    #[test]
    fn normalizes_supported_log_levels() {
        assert_eq!(normalize_log_level("debug"), Ok("debug"));
        assert_eq!(normalize_log_level(" WARNING "), Ok("warn"));
        assert!(normalize_log_level("verbose").is_err());
    }

    #[tokio::test]
    async fn media_info_probe_locks_are_shared_and_released() {
        let locks = KeyedAsyncLocks::default();
        let item_id = Uuid::new_v4();
        let first = locks.lock_for(item_id.to_string());
        let second = locks.lock_for(item_id.to_string());
        assert!(Arc::ptr_eq(&first, &second));

        drop(first);
        drop(second);
        let replacement = locks.lock_for(item_id.to_string());
        assert_eq!(Arc::strong_count(&replacement), 1);
    }

    #[tokio::test]
    async fn keyed_locks_serialize_same_cache_miss() {
        let locks = Arc::new(KeyedAsyncLocks::<String>::default());
        let first = locks.lock_for("poster-variant".into());
        let first_guard = first.lock().await;
        let second = locks.lock_for("poster-variant".into());
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _second_guard = second.lock().await;
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        drop(first_guard);
        assert!(entered_rx.await.is_ok());
    }

    #[tokio::test]
    async fn image_render_scheduler_prefers_latest_request_without_starving_other_users() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let first_user = Uuid::new_v4();
        let second_user = Uuid::new_v4();
        let active = scheduler.acquire(first_user).await.unwrap();
        let (order_tx, mut order_rx) = mpsc::unbounded_channel();

        for (user_id, label) in [
            (first_user, "oldest"),
            (second_user, "other-user"),
            (first_user, "latest"),
        ] {
            let scheduler = Arc::clone(&scheduler);
            let order_tx = order_tx.clone();
            tokio::spawn(async move {
                let _permit = scheduler.acquire(user_id).await.unwrap();
                let _ = order_tx.send(label);
            });
            tokio::task::yield_now().await;
        }
        drop(order_tx);
        drop(active);

        let mut order = Vec::new();
        for _ in 0..3 {
            order.push(
                tokio::time::timeout(std::time::Duration::from_secs(1), order_rx.recv())
                    .await
                    .expect("scheduler should wake a waiting request")
                    .expect("sender should remain available"),
            );
        }
        assert_eq!(order, ["latest", "other-user", "oldest"]);
    }

    #[tokio::test]
    async fn image_render_scheduler_never_discards_a_queued_request() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let user_id = Uuid::new_v4();
        let active = scheduler.acquire(user_id).await.unwrap();
        let (done_tx, mut done_rx) = mpsc::unbounded_channel();

        for label in 0..17 {
            let scheduler = Arc::clone(&scheduler);
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                let _permit = scheduler.acquire(user_id).await.unwrap();
                let _ = done_tx.send(label);
            });
            tokio::task::yield_now().await;
        }
        drop(done_tx);
        drop(active);

        let mut completed = Vec::new();
        while completed.len() < 17 {
            completed.push(
                tokio::time::timeout(std::time::Duration::from_secs(1), done_rx.recv())
                    .await
                    .expect("scheduler should wake every queued request")
                    .expect("request sender should remain available"),
            );
        }
        completed.sort_unstable();
        assert_eq!(completed, (0..17).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn image_render_scheduler_allows_its_bounded_parallelism() {
        let scheduler = Arc::new(ImageRenderScheduler::new(2));
        let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();
        let second = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            scheduler.acquire(Uuid::new_v4()),
        )
        .await
        .expect("second lane should be admitted immediately")
        .unwrap();

        let waiting_scheduler = Arc::clone(&scheduler);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _third = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        drop(first);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), entered_rx)
                .await
                .expect("queued request should enter after a lane is released")
                .is_ok()
        );
        drop(second);
    }

    #[tokio::test]
    async fn image_render_scheduler_set_max_concurrent_wakes_waiters_live() {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let first = scheduler.acquire(Uuid::new_v4()).await.unwrap();

        let waiting_scheduler = Arc::clone(&scheduler);
        let (entered_tx, mut entered_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _second = waiting_scheduler.acquire(Uuid::new_v4()).await.unwrap();
            let _ = entered_tx.send(());
        });
        tokio::task::yield_now().await;
        assert!(entered_rx.try_recv().is_err());

        // Raising concurrency live must immediately wake the queued waiter
        // without waiting for `first` to drop.
        scheduler.set_max_concurrent(3);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), entered_rx)
                .await
                .expect("raising max_concurrent must immediately admit queued waiter")
                .is_ok()
        );
        drop(first);
    }

    #[tokio::test]
    async fn image_render_scheduler_recovers_slot_when_granted_waiter_is_cancelled_before_polling()
    {
        let scheduler = Arc::new(ImageRenderScheduler::new(1));
        let user_id = Uuid::new_v4();

        // Hold the sole lane.
        let active = scheduler.acquire(user_id).await.unwrap();

        // Poll a queued future once so its oneshot sender is registered, then
        // never poll it again. Dropping `active` transfers the armed permit
        // into `doomed_waiter`'s oneshot channel; dropping `doomed_waiter`
        // afterwards must automatically release the lane.
        let mut doomed_waiter = Box::pin(scheduler.acquire(user_id));
        let noop_waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(noop_waker);
        assert!(doomed_waiter.as_mut().poll(&mut cx).is_pending());

        // Also register a burst of waiters that disconnect before `release()`.
        for _ in 0..32 {
            let mut cancelled = Box::pin(scheduler.acquire(user_id));
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
            drop(cancelled);
        }

        drop(active);
        // `doomed_waiter` now holds the granted permit unread inside its channel.
        drop(doomed_waiter);

        // If the slot leaked, this acquire would hang forever.
        let next = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            scheduler.acquire(user_id),
        )
        .await
        .expect("cancelled waiter must not leak the render slot")
        .unwrap();
        drop(next);

        let queue = scheduler.queue.lock().unwrap();
        assert_eq!(queue.active, 0);
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn login_rate_limiter_enforces_account_and_ip_windows_and_clears_on_success() {
        use super::{
            LOGIN_ACCOUNT_LOCKOUT, LOGIN_IP_LOCKOUT, LOGIN_IP_MAX_FAILURES, LoginRateLimiter,
        };
        use std::time::{Duration, Instant};

        let limiter = LoginRateLimiter::default();
        let ip: std::net::IpAddr = "203.0.113.42".parse().unwrap();
        let start = Instant::now();

        for _ in 0..4 {
            assert!(limiter.check_at(start, ip, "alice").is_ok());
            limiter.record_failure_at(start, ip, "alice");
        }
        assert!(limiter.check_at(start, ip, "alice").is_ok());
        // 5th failure locks out (ip, alice) for 5 minutes while bob remains allowed.
        limiter.record_failure_at(start, ip, "alice");
        let wait = limiter.check_at(start, ip, "alice").unwrap_err();
        assert_eq!(wait, LOGIN_ACCOUNT_LOCKOUT);
        assert!(limiter.check_at(start, ip, "bob").is_ok());

        // Lockout expires cleanly after 5 minutes.
        let after_lockout = start + LOGIN_ACCOUNT_LOCKOUT + Duration::from_secs(1);
        assert!(limiter.check_at(after_lockout, ip, "alice").is_ok());

        // Successful login clears account failures immediately.
        for _ in 0..4 {
            limiter.record_failure_at(after_lockout, ip, "alice");
        }
        limiter.record_success(ip, "alice");
        limiter.record_failure_at(after_lockout, ip, "alice");
        assert!(limiter.check_at(after_lockout, ip, "alice").is_ok());

        // 20 failures across distinct accounts lock out the whole IP for 10 minutes.
        let ip_sweep: std::net::IpAddr = "198.51.100.88".parse().unwrap();
        for idx in 0..LOGIN_IP_MAX_FAILURES {
            assert!(
                limiter
                    .check_at(start, ip_sweep, &format!("u{idx}"))
                    .is_ok()
            );
            limiter.record_failure_at(start, ip_sweep, &format!("u{idx}"));
        }
        assert_eq!(
            limiter.check_at(start, ip_sweep, "fresh_user").unwrap_err(),
            LOGIN_IP_LOCKOUT
        );

        // True sliding window: 3 failures at t=0 + 2 failures at t=10m lock out at t=10m;
        // whereas 3 failures at t=0 + 2 failures at t=16m do NOT lock out because the
        // earlier 3 aged out of the 15-minute sliding window.
        let sliding_ip: std::net::IpAddr = "203.0.113.99".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..3 {
            limiter.record_failure_at(t0, sliding_ip, "carol");
        }
        let t10 = t0 + Duration::from_secs(10 * 60);
        limiter.record_failure_at(t10, sliding_ip, "carol");
        assert!(limiter.check_at(t10, sliding_ip, "carol").is_ok());
        limiter.record_failure_at(t10, sliding_ip, "carol");
        assert_eq!(
            limiter.check_at(t10, sliding_ip, "carol").unwrap_err(),
            LOGIN_ACCOUNT_LOCKOUT
        );

        let sliding_ip2: std::net::IpAddr = "203.0.113.100".parse().unwrap();
        for _ in 0..3 {
            limiter.record_failure_at(t0, sliding_ip2, "dave");
        }
        let t16 = t0 + Duration::from_secs(16 * 60);
        for _ in 0..2 {
            limiter.record_failure_at(t16, sliding_ip2, "dave");
        }
        assert!(
            limiter.check_at(t16, sliding_ip2, "dave").is_ok(),
            "failures older than the 15-minute sliding window must age out"
        );
    }

    #[tokio::test]
    async fn has_active_playback_expires_stale_uncaught_disconnects() {
        use super::{ApiState, PLAYBACK_ACTIVE_RUNTIME_TTL, PlaybackRuntimeSnapshot};
        use emby_core::{config::AppConfig, state::AppState};
        use emby_media::transcode::TranscodeManager;
        use std::sync::Arc;

        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "active-playback-ttl-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        let transcode =
            TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool, config, tx, None);
        let state = ApiState::new(app, Arc::new(transcode));

        let now = std::time::Instant::now();
        assert!(!state.has_active_playback_at(now));

        state.cache_playback_runtime(
            "sess-1",
            PlaybackRuntimeSnapshot {
                item_id: 42,
                resolved_item_id: 42,
                user_id: Uuid::new_v4(),
                play_session_id: Some("ps-1".into()),
                run_time_ticks: Some(60_000_000),
                ..Default::default()
            },
        );
        assert!(state.has_active_playback_at(now));
        assert!(
            !state.has_active_playback_at(
                now + PLAYBACK_ACTIVE_RUNTIME_TTL + std::time::Duration::from_secs(1)
            ),
            "uncleanly disconnected playback must expire so background DB polling can go idle"
        );
    }

    #[test]
    fn image_target_cache_enforces_epoch_ttl_capacity_and_eviction() {
        use super::ImageTargetCache;
        use emby_db::repo::images::MediaVersionImageTarget;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let make_target = |entity_id: i64, library_id: i64| {
            Arc::new(MediaVersionImageTarget {
                entity_id,
                library_id,
                item_type: "Movie".into(),
                official_rating: None,
                tags: serde_json::json!([]),
                image: None,
            })
        };

        let cache = ImageTargetCache::new(2, Duration::from_secs(60));
        let t0 = Instant::now();
        cache.insert_at(10, "Primary", 0, make_target(100, 1), 1, t0);
        cache.insert_at(20, "Backdrop", 1, make_target(200, 2), 1, t0);
        assert_eq!(cache.len(), 2);
        assert_eq!(
            cache.get_at(10, "Primary", 0, 1, t0).unwrap().entity_id,
            100
        );

        // Capacity bound evicts the oldest entry (10).
        cache.insert_at(30, "Primary", 0, make_target(300, 3), 1, t0);
        assert_eq!(cache.len(), 2);
        assert!(cache.get_at(10, "Primary", 0, 1, t0).is_none());
        assert_eq!(
            cache.get_at(20, "Backdrop", 1, 1, t0).unwrap().entity_id,
            200
        );
        assert_eq!(
            cache.get_at(30, "Primary", 0, 1, t0).unwrap().entity_id,
            300
        );

        // TTL expiry hides entries without mutating epoch.
        let after_ttl = t0 + Duration::from_secs(61);
        assert!(cache.get_at(20, "Backdrop", 1, 1, after_ttl).is_none());

        // Single-entry eviction removes only the targeted slot.
        cache.evict(20, "Backdrop", 1);
        assert!(cache.get_at(20, "Backdrop", 1, 1, t0).is_none());
        assert!(cache.get_at(30, "Primary", 0, 1, t0).is_some());

        // Advancing catalog epoch immediately invalidates all prior entries and
        // clears stale slots on the next fill.
        assert!(cache.get_at(30, "Primary", 0, 2, t0).is_none());
        cache.insert_at(40, "Primary", 0, make_target(400, 4), 2, t0);
        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache.get_at(40, "Primary", 0, 2, t0).unwrap().entity_id,
            400
        );

        // Stale inserts from an older epoch (< cache.epoch) must be ignored
        // without wiping entries already populated at the newer epoch.
        cache.insert_at(99, "Primary", 0, make_target(999, 9), 1, t0);
        assert_eq!(cache.len(), 1);
        assert!(cache.get_at(99, "Primary", 0, 1, t0).is_none());
        assert!(cache.get_at(99, "Primary", 0, 2, t0).is_none());
        assert_eq!(
            cache.get_at(40, "Primary", 0, 2, t0).unwrap().entity_id,
            400,
            "stale epoch < cache.epoch insert must not wipe newer cache.epoch entries"
        );

        // Evicting and re-inserting a hot key must NOT let its stale FIFO queue
        // entry delete the newly re-inserted entry, and queue compaction must
        // preserve all live entries without a full-cache wipe.
        cache.insert_at(50, "Primary", 0, make_target(500, 5), 2, t0);
        for round in 0..10 {
            cache.evict(40, "Primary", 0);
            cache.insert_at(40, "Primary", 0, make_target(400 + round, 4), 2, t0);
        }
        assert_eq!(cache.len(), 2);
        assert!(cache.get_at(40, "Primary", 0, 2, t0).is_some());
        assert!(cache.get_at(50, "Primary", 0, 2, t0).is_some());

        // Next insert must evict 50 (the true oldest live entry), NOT 40!
        cache.insert_at(60, "Primary", 0, make_target(600, 6), 2, t0);
        assert_eq!(cache.len(), 2);
        assert!(
            cache.get_at(40, "Primary", 0, 2, t0).is_some(),
            "stale queue entries from prior evictions must not evict newly re-inserted hot entry"
        );
        assert!(cache.get_at(50, "Primary", 0, 2, t0).is_none());
        assert!(cache.get_at(60, "Primary", 0, 2, t0).is_some());
    }

    #[tokio::test]
    async fn user_media_read_cache_locks_do_not_serialize_distinct_users() {
        use super::ApiState;
        use emby_core::{config::AppConfig, state::AppState};
        use emby_media::transcode::TranscodeManager;

        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "user-lock-isolation-test".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        let transcode =
            TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool, config, tx, None);
        let state = ApiState::new(app, Arc::new(transcode));

        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let (a_entered_tx, a_entered_rx) = oneshot::channel();
        let (release_a_tx, release_a_rx) = oneshot::channel();

        let state_a = state.clone();
        let handle_a = tokio::spawn(async move {
            state_a
                .get_or_compute_user_media_read_json(
                    user_a,
                    "user-views:false",
                    Duration::from_secs(60),
                    || async move {
                        let _ = a_entered_tx.send(());
                        let _ = release_a_rx.await;
                        Ok(serde_json::json!({"user": "a"}))
                    },
                )
                .await
                .unwrap()
        });

        a_entered_rx.await.unwrap();
        // While user_a holds its per-user lock on "user-views:false", user_b must
        // compute immediately without blocking on user_a!
        let b_val = timeout(
            Duration::from_millis(200),
            state.get_or_compute_user_media_read_json(
                user_b,
                "user-views:false",
                Duration::from_secs(60),
                || async { Ok(serde_json::json!({"user": "b"})) },
            ),
        )
        .await
        .expect("distinct users must not serialize on the same cache key lock")
        .unwrap();
        assert_eq!(b_val, serde_json::json!({"user": "b"}));

        let _ = release_a_tx.send(());
        let a_val = handle_a.await.unwrap();
        assert_eq!(a_val, serde_json::json!({"user": "a"}));
    }
}
