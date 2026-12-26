use super::*;

#[derive(Clone)]
pub(super) struct ImageState {
    remote_image_download_pending: Arc<InflightClaimSet<String>>,
    rendered_image_memory_cache: Arc<RenderedImageMemoryCache>,
    image_dimension_cache: Arc<ImageDimensionCache>,
    image_target_cache: Arc<ImageTargetCache>,
    inflight_renders: Arc<DashMap<String, Arc<InflightRenderJob>>>,
    rendered_image_disk_write_semaphore: Arc<tokio::sync::Semaphore>,
    rendered_image_disk_write_queue_semaphore: Arc<tokio::sync::Semaphore>,

    /// Coalesces repeated admin requests to download the same artwork before
    /// they race to overwrite one image row and cache file.
    remote_image_download_locks: Arc<KeyedAsyncLocks<String>>,

    /// Gives newly visible artwork priority within one user's scrolling burst
    /// while preserving a small bounded set of decode lanes for the whole
    /// server.
    image_render_scheduler: Arc<ImageRenderScheduler>,
    /// Remote artwork is an administrative/background path. Bound network
    /// reads and cache writes so a bulk metadata action cannot crowd out
    /// playback-facing work or create an unbounded upstream burst.
    remote_image_download_semaphore: Arc<tokio::sync::Semaphore>,

    /// Reuses the connection pool for remote artwork and rebuilds it only
    /// when an administrator changes the configured HTTP proxy.
    image_http_client: Arc<ProxyHttpClientCache>,
}

impl Default for ImageState {
    fn default() -> Self {
        Self {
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

            remote_image_download_locks: Arc::new(KeyedAsyncLocks::default()),

            image_render_scheduler: Arc::new(ImageRenderScheduler::new(
                default_image_render_concurrency(),
            )),
            remote_image_download_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),

            image_http_client: Arc::new(ProxyHttpClientCache::new()),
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

    pub(super) fn get_at(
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

    pub(super) fn insert_at(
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
    pub(super) fn join_or_start(
        map: &Arc<DashMap<String, Arc<InflightRenderJob>>>,
        key: String,
    ) -> Self {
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

impl ApiState {
    #[cfg(test)]
    pub(crate) fn with_rendered_image_memory_cache_budget(mut self, max_bytes: usize) -> Self {
        Arc::make_mut(&mut self.images).rendered_image_memory_cache = Arc::new(
            RenderedImageMemoryCache::new(max_bytes, MAX_RENDERED_IMAGE_MEM_ENTRY_BYTES),
        );
        self
    }

    pub(crate) fn try_claim_remote_image_download(
        &self,
        key: String,
    ) -> Option<InflightGuard<String>> {
        self.images.remote_image_download_pending.try_claim(key)
    }

    pub(crate) fn get_cached_rendered_image(
        &self,
        canonical_key: &str,
    ) -> Option<CachedRenderedImage> {
        self.images.rendered_image_memory_cache.get(canonical_key)
    }

    pub(crate) fn insert_cached_rendered_image(
        &self,
        canonical_key: String,
        image: CachedRenderedImage,
    ) -> bool {
        self.images
            .rendered_image_memory_cache
            .insert(canonical_key, image)
    }

    pub(crate) fn cached_image_dimensions(&self, source_tag: &str) -> Option<(u32, u32)> {
        self.images.image_dimension_cache.get(source_tag)
    }

    pub(crate) fn cache_image_dimensions(&self, source_tag: String, dimensions: (u32, u32)) {
        self.images
            .image_dimension_cache
            .insert(source_tag, dimensions);
    }

    pub(crate) fn cached_media_version_image_target(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
        epoch: u64,
    ) -> Option<Arc<MediaVersionImageTarget>> {
        self.images
            .image_target_cache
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
        self.images
            .image_target_cache
            .insert(item_id, image_type, index, target, epoch);
    }

    pub(crate) fn evict_cached_media_version_image_target(
        &self,
        item_id: i64,
        image_type: &str,
        index: i32,
    ) {
        self.images
            .image_target_cache
            .evict(item_id, image_type, index);
    }

    pub(crate) fn join_or_start_inflight_render(
        &self,
        canonical_key: String,
    ) -> InflightRenderJoin {
        InflightRenderJoin::join_or_start(&self.images.inflight_renders, canonical_key)
    }

    #[cfg(test)]
    pub(crate) fn inflight_render_queued_waiters(&self, key: &str) -> Option<usize> {
        let job = self.images.inflight_renders.get(key)?.clone();
        Some(match *lock_unpoisoned(&job.phase) {
            InflightPhase::Queued { waiters } => waiters,
            _ => 0,
        })
    }

    pub(crate) fn try_acquire_rendered_image_disk_write_queue_permit(
        &self,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.images
            .rendered_image_disk_write_queue_semaphore
            .clone()
            .try_acquire_owned()
            .ok()
    }

    pub(crate) async fn acquire_rendered_image_disk_write_permit(
        &self,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.images
            .rendered_image_disk_write_semaphore
            .clone()
            .acquire_owned()
            .await
            .ok()
    }

    pub(crate) fn remote_image_download_lock(&self, cache_key: String) -> Arc<Mutex<()>> {
        self.images.remote_image_download_locks.lock_for(cache_key)
    }

    pub(crate) async fn acquire_image_render_permit(&self) -> AppResult<ImageRenderPermit> {
        self.images
            .image_render_scheduler
            .acquire(Uuid::nil())
            .await
    }

    pub(crate) async fn acquire_image_render_permit_for_user(
        &self,
        user_id: Uuid,
    ) -> AppResult<ImageRenderPermit> {
        self.images.image_render_scheduler.acquire(user_id).await
    }

    pub(crate) async fn acquire_remote_image_download_permit(
        &self,
    ) -> AppResult<tokio::sync::SemaphorePermit<'_>> {
        self.images
            .remote_image_download_semaphore
            .acquire()
            .await
            .map_err(|_| AppError::ServiceUnavailable("远程图片下载并发队列暂不可用".into()))
    }

    pub fn set_image_render_concurrency(&self, limit: usize) {
        self.images
            .image_render_scheduler
            .set_max_concurrent(limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY));
    }

    pub(crate) async fn image_http_client(&self) -> AppResult<reqwest::Client> {
        // Redirects are followed by the image route only after every target
        // has passed the same SSRF checks as the original URL.
        self.images
            .image_http_client
            .get_or_build(&self.inner, |builder| {
                builder
                    .timeout(Duration::from_secs(60))
                    .redirect(reqwest::redirect::Policy::none())
            })
            .await
            .map_err(Into::into)
    }
}
