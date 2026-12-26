//! Background probe, scrape and notification work after scan reconciliation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use emby_app::metadata_scrape::{ScrapeMode, ScrapeRequest};
use emby_core::concurrency::{lock_unpoisoned, until_cancelled};
use emby_db::models::MediaItemRow;
use emby_db::repo::items;
use emby_metadata::scraper::ScrapeOutcome;
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::{LibraryScan, ScanChanges, scan_is_cancelled};
use crate::media_parser::media_info_requires_background_probe;
use crate::metadata_queue::{MetadataPlan, MetadataWork, ProbePlan, QueuedMetadataItem};
use crate::mount_guard::library_option_bool;
use crate::{intro_detection, video_previews};

const POST_SCAN_LOAD_CHUNK: usize = 256;

#[derive(Clone, Copy)]
enum MediaPhase {
    Metadata,
    Probe,
}

#[derive(Clone, Copy)]
struct MediaPipelineConfig {
    refresh_metadata: bool,
    metadata_scrape_concurrency: usize,
    media_info_concurrency: usize,
}

trait MediaPhaseOps: Send + Sync + 'static {
    type Row: Send + 'static;

    fn preload(
        &self,
        batch: &[QueuedMetadataItem],
    ) -> impl std::future::Future<Output = HashMap<i64, Self::Row>> + Send;

    fn run_phase1_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<Self::Row>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static;

    fn on_phase1_complete(&self) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;

    fn run_phase2_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<Self::Row>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static;
}

fn media_phase_cancelled(cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>) -> bool {
    cancel_rx.is_some_and(|rx| *rx.borrow())
}

async fn run_media_phase<O: MediaPhaseOps>(
    ops: &Arc<O>,
    media_items: &[QueuedMetadataItem],
    spool: Option<&mut tokio::fs::File>,
    concurrency: usize,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
    phase: MediaPhase,
) -> anyhow::Result<()> {
    let limit = concurrency.clamp(1, 16);
    // Batch-load rows in chunks of 256 to eliminate per-item
    // `get_by_id` round trips while keeping the live task set bounded.
    let mut processing_tasks = JoinSet::new();
    let mut pending_batch: Vec<QueuedMetadataItem> = Vec::with_capacity(POST_SCAN_LOAD_CHUNK);
    let mut spool_lines = spool.map(|file| BufReader::new(file).lines());
    // Filter before cloning and loading rows. A probe-only rescan must
    // never schedule a provider call or a durable scrape retry.
    let scheduled = |item: &QueuedMetadataItem| match phase {
        MediaPhase::Metadata => item.metadata != MetadataPlan::Skip,
        MediaPhase::Probe => item.probe != ProbePlan::Skip,
    };
    let mut media_iter = media_items.iter().filter(|item| scheduled(item));
    let mut source_exhausted = false;

    while !source_exhausted && !media_phase_cancelled(cancel_rx) {
        while pending_batch.len() < POST_SCAN_LOAD_CHUNK && !media_phase_cancelled(cancel_rx) {
            if let Some(lines) = spool_lines.as_mut() {
                if let Some(line) = lines.next_line().await? {
                    let queued: QueuedMetadataItem = serde_json::from_str(&line)?;
                    if scheduled(&queued) {
                        pending_batch.push(queued);
                    }
                    continue;
                }
                spool_lines = None;
            }
            if let Some(queued) = media_iter.next() {
                pending_batch.push(queued.clone());
            } else {
                source_exhausted = true;
                break;
            }
        }
        if pending_batch.is_empty() || media_phase_cancelled(cancel_rx) {
            break;
        }
        let mut preloaded = ops.preload(&pending_batch).await;
        for queued in pending_batch.drain(..) {
            if media_phase_cancelled(cancel_rx) {
                break;
            }
            while processing_tasks.len() >= limit {
                if let Some(Err(error)) = processing_tasks.join_next().await {
                    warn!("Background library processing task failed: {error}");
                }
            }
            let row = preloaded.remove(&queued.id);
            match phase {
                MediaPhase::Metadata => {
                    processing_tasks.spawn(Arc::clone(ops).run_phase1_item(queued, row));
                }
                MediaPhase::Probe => {
                    processing_tasks.spawn(Arc::clone(ops).run_phase2_item(queued, row));
                }
            }
        }
    }
    while let Some(result) = processing_tasks.join_next().await {
        if let Err(error) = result {
            warn!("Background library processing task failed: {error}");
        }
    }
    Ok(())
}

/// Scrape all `Series` items concurrently up to `concurrency`, wait for the
/// phase barrier so parent provider IDs and any duplicate-series merges commit,
/// and then scrape all `Season` items concurrently up to `concurrency`.
async fn run_hierarchy_phases<O: MediaPhaseOps>(
    ops: &Arc<O>,
    hierarchy_items: &[QueuedMetadataItem],
    concurrency: usize,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> anyhow::Result<()> {
    let mut series_items = Vec::new();
    let mut season_items = Vec::new();
    for item in hierarchy_items {
        if item.item_type.eq_ignore_ascii_case("Series") {
            series_items.push(item.clone());
        } else {
            season_items.push(item.clone());
        }
    }
    if !series_items.is_empty() && !media_phase_cancelled(cancel_rx) {
        run_media_phase(
            ops,
            &series_items,
            None,
            concurrency,
            cancel_rx,
            MediaPhase::Metadata,
        )
        .await?;
    }
    if !season_items.is_empty() && !media_phase_cancelled(cancel_rx) {
        run_media_phase(
            ops,
            &season_items,
            None,
            concurrency,
            cancel_rx,
            MediaPhase::Metadata,
        )
        .await?;
    }
    Ok(())
}

/// Decouple metadata scraping (Phase 1) from slow background `ffprobe` work
/// (Phase 2) so cloud mounts with `media_info_concurrency = 1` never block
/// concurrent metadata enrichment or delay publishing scraped titles/artwork.
async fn run_two_phase_media<O: MediaPhaseOps>(
    ops: &Arc<O>,
    media_items: &[QueuedMetadataItem],
    mut spool: Option<tokio::fs::File>,
    cfg: MediaPipelineConfig,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> anyhow::Result<()> {
    if cfg.refresh_metadata && !media_phase_cancelled(cancel_rx) {
        run_media_phase(
            ops,
            media_items,
            spool.as_mut(),
            cfg.metadata_scrape_concurrency,
            cancel_rx,
            MediaPhase::Metadata,
        )
        .await?;
        if !media_phase_cancelled(cancel_rx)
            && let Some(file) = spool.as_mut()
        {
            file.rewind().await?;
        }
        ops.on_phase1_complete().await?;
    }
    if !media_phase_cancelled(cancel_rx) {
        run_media_phase(
            ops,
            media_items,
            spool.as_mut(),
            cfg.media_info_concurrency,
            cancel_rx,
            MediaPhase::Probe,
        )
        .await?;
    }
    Ok(())
}

struct PostScanState {
    pending_new_entities: HashSet<i64>,
    scrape_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl PostScanState {
    fn shared(pending_new_entities: HashSet<i64>) -> std::sync::Mutex<Self> {
        std::sync::Mutex::new(Self {
            pending_new_entities,
            scrape_guard: None,
        })
    }

    fn claim_notification(&mut self, entity_id: i64) -> bool {
        self.pending_new_entities.remove(&entity_id)
    }
}

struct PostScan {
    scan: LibraryScan,
    defer_movie_collection_sync: bool,
    touched_tmdb_collections: tokio::sync::Mutex<HashMap<String, Option<String>>>,
    metadata_updated: AtomicBool,
    tracking: std::sync::Mutex<PostScanState>,
}

impl LibraryScan {
    pub(super) async fn enrich(
        self,
        changes: ScanChanges,
        work: Option<MetadataWork>,
    ) -> anyhow::Result<()> {
        let had_catalog_changes =
            changes.inserted > 0 || changes.removed_count > 0 || changes.updated_count > 0;
        let Some(work) = work else {
            if !self.is_incremental_scan || !changes.touched_series_ids.is_empty() {
                self.detect_markers(&changes.touched_series_ids).await;
            }
            if had_catalog_changes {
                self.refresh_smart_collections().await;
            }
            return Ok(());
        };
        let defer_movie_collection_sync = self.lib.r#type == "movies"
            && library_option_bool(&self.opts, "ImportCollections", false);
        let post = Arc::new(PostScan {
            scan: self,
            defer_movie_collection_sync,
            touched_tmdb_collections: Default::default(),
            metadata_updated: AtomicBool::new(false),
            tracking: PostScanState::shared(changes.new_entity_ids),
        });
        post.process_work(work).await?;
        post.scan.detect_markers(&changes.touched_series_ids).await;
        post.scan.refresh_smart_collections().await;
        // Make the results of all post-scan work visible to clients at once.
        post.scan.state.invalidate_media_read_cache().await;
        Ok(())
    }

    async fn refresh_smart_collections(&self) {
        if scan_is_cancelled(&self.cancel_rx) {
            return;
        }
        if let Err(error) =
            emby_app::smart_collections::refresh_all_smart_collections(&self.state).await
        {
            warn!(%error, "Failed to refresh smart collections after library scan");
        }
    }

    async fn detect_markers(&self, touched_series_ids: &HashSet<i64>) {
        if scan_is_cancelled(&self.cancel_rx) || !self.detect_markers_after_scan {
            return;
        }
        let series_scope = self.is_incremental_scan.then_some(touched_series_ids);
        if let Err(error) = intro_detection::detect_intro_markers_scoped(
            &self.state,
            Some(self.lib.id),
            series_scope,
            self.cancel_rx.clone(),
            None,
        )
        .await
        {
            warn!("Intro marker detection after scan failed: {error:#}");
        }
    }
}

impl MediaPhaseOps for PostScan {
    type Row = MediaItemRow;

    fn preload(
        &self,
        batch: &[QueuedMetadataItem],
    ) -> impl std::future::Future<Output = HashMap<i64, Self::Row>> + Send {
        PostScan::preload(self, batch)
    }

    fn run_phase1_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<Self::Row>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        PostScan::scrape_and_notify_item(self, queued, preloaded_row)
    }

    fn on_phase1_complete(&self) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
        PostScan::publish_phase1_metadata(self)
    }

    fn run_phase2_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<Self::Row>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        PostScan::probe_and_maybe_notify_item(self, queued, preloaded_row)
    }
}

impl PostScan {
    fn release_scrape_guard(&self) {
        let guard = lock_unpoisoned(&self.tracking).scrape_guard.take();
        if let Some(guard) = guard {
            drop(guard);
            // Wake the event-driven resume worker AFTER releasing `LIBRARY_SCRAPES`
            // so any remaining queued items are resumed immediately without hitting
            // the lock and sleeping through a busy-retry interval.
            self.scan.state.notify_scrape_queue();
        }
    }

    async fn publish_phase1_metadata(&self) -> anyhow::Result<()> {
        self.release_scrape_guard();
        if self.metadata_updated.swap(false, Ordering::AcqRel) {
            items::refresh_library_item_counts(&self.scan.state.db, self.scan.lib.id).await?;
            self.sync_collections().await;
            self.scan.state.invalidate_media_read_cache().await;
        }
        Ok(())
    }

    async fn process_work(self: &Arc<Self>, mut work: MetadataWork) -> anyhow::Result<()> {
        let state = &self.scan.state;
        let cancel_rx = &self.scan.cancel_rx;
        let lock = crate::metadata_resume::LIBRARY_SCRAPES.lock_for(self.scan.lib.id);
        if self.scan.refresh_metadata {
            let Some(guard) = until_cancelled(cancel_rx.as_ref(), lock.lock_owned()).await else {
                return Ok(());
            };
            work.persist_scrapes(
                &state.db,
                self.scan.lib.id,
                self.scan
                    .provider_bundle
                    .has_effective_sources_for_library(&self.scan.opts, &self.scan.lib.r#type),
                cancel_rx.as_ref(),
            )
            .await?;
            lock_unpoisoned(&self.tracking).scrape_guard = Some(guard);
        }
        self.process_hierarchy(&work.hierarchy_items).await;
        let media_result = self.process_media(work.media_items, work.spool).await;
        self.release_scrape_guard();
        media_result?;
        if self.metadata_updated.swap(false, Ordering::AcqRel) {
            items::refresh_library_item_counts(&state.db, self.scan.lib.id).await?;
        }
        self.sync_collections().await;
        if !scan_is_cancelled(cancel_rx)
            && let Some(ids) = work.captured_ids
            && let Err(error) = video_previews::extract_new_video_previews(
                state,
                self.scan.lib.id,
                &ids,
                cancel_rx.clone(),
            )
            .await
        {
            warn!("Post-scan video preview extraction failed: {error:#}");
        }
        Ok(())
    }

    async fn preload(&self, batch: &[QueuedMetadataItem]) -> HashMap<i64, MediaItemRow> {
        let ids: Vec<i64> = batch.iter().map(|item| item.id).collect();
        items::get_by_ids(&self.scan.state.db, &ids)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.id, row))
            .collect()
    }

    async fn process_hierarchy(self: &Arc<Self>, hierarchy_items: &[QueuedMetadataItem]) {
        if !self.scan.refresh_metadata || hierarchy_items.is_empty() {
            return;
        }
        // Resolve Series provider IDs concurrently first, await the phase barrier,
        // and then resolve Season items concurrently.
        if let Err(error) = run_hierarchy_phases(
            self,
            hierarchy_items,
            self.scan.enhancements.metadata_scrape_concurrency,
            self.scan.cancel_rx.as_ref(),
        )
        .await
        {
            warn!("Hierarchy metadata processing failed: {error}");
        }
    }

    async fn process_media(
        self: &Arc<Self>,
        media_items: Vec<QueuedMetadataItem>,
        spool: Option<tokio::fs::File>,
    ) -> anyhow::Result<()> {
        let enhancements = &self.scan.enhancements;
        run_two_phase_media(
            self,
            &media_items,
            spool,
            MediaPipelineConfig {
                refresh_metadata: self.scan.refresh_metadata,
                metadata_scrape_concurrency: enhancements.metadata_scrape_concurrency,
                media_info_concurrency: enhancements.media_info_concurrency,
            },
            self.scan.cancel_rx.as_ref(),
        )
        .await
    }

    async fn load_item_row(
        &self,
        item_id: i64,
        preloaded_row: Option<MediaItemRow>,
    ) -> Option<MediaItemRow> {
        match preloaded_row {
            Some(row) => Some(row),
            None => match items::get_by_id(&self.scan.state.db, item_id).await {
                Ok(Some(row)) => Some(row),
                Ok(None) => {
                    warn!("Skipping background processing for missing item {item_id}");
                    None
                }
                Err(error) => {
                    warn!("Cannot load item {item_id} for background processing: {error}");
                    None
                }
            },
        }
    }

    async fn scrape_and_notify_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<MediaItemRow>,
    ) {
        let cancel_rx = &self.scan.cancel_rx;
        if scan_is_cancelled(cancel_rx) {
            return;
        }
        let Some(stored_row) = self.load_item_row(queued.id, preloaded_row).await else {
            return;
        };
        self.scrape_item(&queued, &stored_row).await;
        if !scan_is_cancelled(cancel_rx) && queued.is_new {
            self.notify_new_item(queued.id, &queued.item_type).await;
        }
    }

    async fn probe_and_maybe_notify_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<MediaItemRow>,
    ) {
        let cancel_rx = &self.scan.cancel_rx;
        if scan_is_cancelled(cancel_rx) {
            return;
        }
        let Some(stored_row) = self.load_item_row(queued.id, preloaded_row).await else {
            return;
        };
        self.probe_item(&queued, &stored_row).await;
        if !self.scan.refresh_metadata && !scan_is_cancelled(cancel_rx) && queued.is_new {
            self.notify_new_item(queued.id, &queued.item_type).await;
        }
    }

    async fn probe_item(&self, queued: &QueuedMetadataItem, stored_row: &MediaItemRow) {
        let state = &self.scan.state;
        let enhancements = &self.scan.enhancements;
        let central_mediainfo_dir_exists = self.scan.central_mediainfo_dir_exists;
        // 媒体探测（统一走 resolve_media_probe，复用目录枚举到的 sidecar 提示避免网盘多余 stat）
        let Some(path) = stored_row.play_path().filter(|_| stored_row.is_playable()) else {
            return;
        };
        let prefer_sidecar =
            queued.probe == ProbePlan::Resolve && enhancements.prefer_strm_mediainfo_sidecar;
        let has_sidecar_candidate = prefer_sidecar
            && (queued.mediainfo_sidecar_path.is_some() || central_mediainfo_dir_exists);
        let needs_media_info = queued.probe == ProbePlan::Live
            || media_info_requires_background_probe(
                &stored_row.media_streams,
                stored_row.strm_target(),
                enhancements.extract_remote_strm_media_info,
                has_sidecar_candidate,
            );
        if !needs_media_info {
            return;
        }
        let source = emby_media::strm::MediaSource::from_resolved_strm_target(path.to_owned());
        if !source.is_remote() && super::path_backed_off(&self.scan.protection, Path::new(path)) {
            debug!(
                "Skipping media probe for '{}' during mount probe backoff",
                queued.name
            );
            return;
        }
        let known_sibling_sidecar = queued
            .sibling_sidecar_checked
            .then_some(queued.mediainfo_sidecar_path.as_deref());
        let outcome =
            emby_media::probe::resolve_media_probe(emby_media::probe::MediaProbeRequest {
                intent: emby_media::probe::ProbeIntent::Scan,
                source: &source,
                media_path: stored_row.path.as_deref().map(Path::new),
                data_dir: &state.config.data_dir,
                prefer_sidecar,
                persist_mode: enhancements.persist_media_info_mode,
                allow_live_probe: self.scan.extract_media_info,
                allow_remote_strm_probe: enhancements.extract_remote_strm_media_info,
                remote_strm_interval_ms: enhancements.remote_strm_probe_interval_ms,
                probe_semaphore: &state.probe_semaphore,
                background_cpu_budget: Some(&state.background_cpu_budget),
                background_probe_gate: Some(&state.background_probe_gate),
                remote_strm_throttle: Some(&state.remote_strm_throttle),
                known_sibling_sidecar,
                check_central_sidecar: central_mediainfo_dir_exists,
                known_local_file_size: stored_row.size,
            })
            .await;
        self.record_probe_outcome(queued.id, &queued.name, path, source.is_remote(), outcome)
            .await;
    }

    async fn record_probe_outcome(
        &self,
        item_id: i64,
        name: &str,
        path: &str,
        is_remote: bool,
        outcome: emby_core::error::AppResult<Option<emby_media::probe::ProbeResult>>,
    ) {
        match outcome {
            Ok(Some(resolved)) => {
                if let Err(e) = items::persist_probed_media(
                    &self.scan.state.db,
                    item_id,
                    &resolved.to_db_fields(),
                )
                .await
                {
                    warn!("Failed to update media info for {item_id}: {e}");
                } else {
                    info!("Probed media info for '{name}'");
                }
            }
            Ok(None) => {}
            Err(e) => {
                if !is_remote && emby_media::probe::is_probe_timeout_error(&e) {
                    let root = super::scan_root_for_path(&self.scan.library_paths, Path::new(path));
                    super::record_mount_failure(&self.scan.protection, root);
                }
                warn!("Probe failed for '{name}': {e}");
            }
        }
    }

    async fn scrape_item(&self, queued: &QueuedMetadataItem, stored_row: &MediaItemRow) {
        let state = &self.scan.state;
        let item_id = queued.id;
        let name = &queued.name;
        let item_type = &queued.item_type;
        let defer_movie_collection_sync = self.defer_movie_collection_sync;
        let mut scrape_opts =
            emby_metadata::scraper::ScrapeOptions::from_library_options(&self.scan.opts, item_type);
        scrape_opts.library_name = Some(self.scan.lib.name.clone());
        scrape_opts.force_title_search = queued.force_title_search;
        scrape_opts.defer_collection_sync =
            defer_movie_collection_sync && item_type.eq_ignore_ascii_case("Movie");
        scrape_opts.replace_local_image_paths = queued.replace_local_image_paths.clone();
        let has_effective_remote = queued.metadata == MetadataPlan::Scrape
            && self
                .scan
                .provider_bundle
                .has_effective_sources_for_options(&scrape_opts);
        if !has_effective_remote && queued.nfo_path.is_none() && queued.image_paths.is_empty() {
            debug!("No providers or local metadata configured, skipping scrape for '{name}'");
            return;
        }
        let sources = if has_effective_remote {
            self.scan.provider_bundle.scrape_sources()
        } else {
            Vec::new()
        };
        let mpath = queued
            .media_path
            .as_deref()
            .or_else(|| stored_row.path.as_deref().map(Path::new));
        let scrape_mode = if queued.metadata == MetadataPlan::LocalSidecars {
            scrape_opts.local_sidecar_only = true;
            scrape_opts.reuse_existing_canonical = false;
            scrape_opts.save_local_metadata = false;
            // Keep `replace_metadata = false` so partial NFO edits update present
            // fields without wiping previously scraped TMDB cast/genres/studios/tags.
            scrape_opts.replace_metadata = false;
            if queued.nfo_path.is_none() {
                scrape_opts.read_local_metadata = false;
            }
            ScrapeMode::LocalSidecarOnly
        } else {
            scrape_opts.reuse_existing_canonical = true;
            ScrapeMode::Queued
        };

        let request = ScrapeRequest {
            item_id,
            name,
            year: queued.year,
            item_type,
            sources: &sources,
            media_path: mpath,
            nfo_path: queued.nfo_path.as_deref(),
            image_paths: &queued.image_paths,
            language: &self.scan.metadata_lang,
            proxy_url: self.scan.proxy_url.as_deref(),
            options: &scrape_opts,
        };
        match emby_app::metadata_scrape::run(
            request,
            state,
            scrape_mode,
            self.scan.cancel_rx.as_ref(),
        )
        .await
        {
            Ok(Some(ScrapeOutcome::Updated {
                tmdb_collection_id,
                tmdb_collection_name,
                ..
            })) => {
                self.metadata_updated.store(true, Ordering::Relaxed);
                if let Some(collection_id) = tmdb_collection_id.filter(|_| {
                    defer_movie_collection_sync && item_type.eq_ignore_ascii_case("Movie")
                }) {
                    let mut guard = self.touched_tmdb_collections.lock().await;
                    guard
                        .entry(collection_id)
                        .and_modify(|existing| {
                            if existing.is_none() && tmdb_collection_name.is_some() {
                                *existing = tmdb_collection_name.clone();
                            }
                        })
                        .or_insert(tmdb_collection_name);
                }
            }
            // A newly bound version can reuse or join an
            // existing complete/locked entity without
            // writing new metadata; invalidate read cache
            // so the new MediaSource is immediately visible.
            Ok(Some(ScrapeOutcome::ReusedExisting)) => {
                self.metadata_updated.store(true, Ordering::Relaxed);
            }
            Ok(Some(ScrapeOutcome::SkippedLocked)) if !stored_row.is_locked() => {
                self.metadata_updated.store(true, Ordering::Relaxed);
            }
            Ok(_) => {}
            Err(e) => warn!("Scrape failed for '{name}': {e}"),
        }
    }

    async fn notify_new_item(&self, item_id: i64, item_type: &str) {
        let state = &self.scan.state;
        let library_id = self.scan.lib.id;
        let want_webhook = state.webhook_tx.is_some();
        let want_scrobble = state.has_any_active_scrobble_users();
        if !matches!(item_type, "Movie" | "Episode")
            || (!want_webhook && !want_scrobble)
            || state.is_library_import_active(library_id)
        {
            return;
        }
        // Resolve the version's final canonical entity after scraping:
        // emit exactly once per entity newly created in this scan, so
        // concurrent multi-version scrapes emit once and attaching to
        // an already-existing (even locked) entity never misfires.
        let final_entity_id = match items::entity_id_for_version(&state.db, item_id).await {
            Ok(Some(entity_id)) => entity_id,
            Ok(None) => return,
            Err(error) => {
                warn!(%item_id, %error, "Failed to resolve final entity for library.new webhook");
                return;
            }
        };
        if lock_unpoisoned(&self.tracking).claim_notification(final_entity_id) {
            if want_webhook {
                state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryNew {
                    library_id,
                    item_ids: vec![item_id],
                });
            }
            if want_scrobble {
                state.emit_scrobble_library_items(library_id, vec![item_id]);
            }
        }
    }

    async fn sync_collections(&self) {
        if !self.defer_movie_collection_sync || scan_is_cancelled(&self.scan.cancel_rx) {
            return;
        }
        let lib = &self.scan.lib;
        let opts = &self.scan.opts;
        let metadata_lang = &self.scan.metadata_lang;
        let collections: Vec<_> = self.touched_tmdb_collections.lock().await.drain().collect();
        if collections.is_empty() {
            return;
        }
        let min_items = opts
            .get("MinCollectionItems")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(2)
            .clamp(1, 50);
        let image_lang = opts
            .get("PreferredImageLanguage")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(metadata_lang);
        for (collection_tmdb_id, fallback_name) in collections {
            if scan_is_cancelled(&self.scan.cancel_rx) {
                break;
            }
            if let Err(error) = emby_metadata::scraper::sync_library_tmdb_collection(
                &self.scan.state.db,
                lib.id,
                &collection_tmdb_id,
                fallback_name.as_deref(),
                min_items,
                &self.scan.state.config.cache_dir,
                metadata_lang,
                image_lang,
                self.scan.proxy_url.as_deref(),
                self.scan.provider_bundle.tmdb.as_deref(),
            )
            .await
            {
                warn!(
                    collection_tmdb_id,
                    "Failed to sync automatic TMDB collection for library '{}': {error}", lib.name
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use emby_core::concurrency::DynamicGate;
    use tokio::sync::{Barrier, watch};

    use super::*;
    use crate::metadata_queue::{MAX_IN_MEMORY_METADATA_ITEMS, MetadataWorkQueue};

    struct MockRow {
        entity_id: i64,
        scraped: bool,
    }

    struct MockPostScan {
        refresh_metadata: bool,
        rows: std::sync::Mutex<HashMap<i64, MockRow>>,
        tracking: std::sync::Mutex<PostScanState>,
        notified_events: std::sync::Mutex<Vec<(i64, &'static str)>>,
        timeline: std::sync::Mutex<Vec<&'static str>>,
        scraped_ids: std::sync::Mutex<Vec<i64>>,
        probed_ids: std::sync::Mutex<Vec<i64>>,
        probed_saw_scraped: std::sync::Mutex<Vec<bool>>,
        preload_calls: AtomicUsize,
        active_scrapes: AtomicUsize,
        max_scrape_concurrency: AtomicUsize,
        active_probes: AtomicUsize,
        max_probe_concurrency: AtomicUsize,
        scrape_barrier: Option<Arc<Barrier>>,
        probe_gate: Arc<DynamicGate>,
        probe_delay: Duration,
        cancel_on_first_scrape: Option<watch::Sender<bool>>,
    }

    impl MockPostScan {
        fn new(refresh_metadata: bool, entity_map: &[(i64, i64)], new_entities: &[i64]) -> Self {
            let rows = entity_map
                .iter()
                .map(|&(item_id, entity_id)| {
                    (
                        item_id,
                        MockRow {
                            entity_id,
                            scraped: false,
                        },
                    )
                })
                .collect();
            Self {
                refresh_metadata,
                rows: std::sync::Mutex::new(rows),
                tracking: PostScanState::shared(new_entities.iter().copied().collect()),
                notified_events: Default::default(),
                timeline: Default::default(),
                scraped_ids: Default::default(),
                probed_ids: Default::default(),
                probed_saw_scraped: Default::default(),
                preload_calls: AtomicUsize::new(0),
                active_scrapes: AtomicUsize::new(0),
                max_scrape_concurrency: AtomicUsize::new(0),
                active_probes: AtomicUsize::new(0),
                max_probe_concurrency: AtomicUsize::new(0),
                scrape_barrier: None,
                probe_gate: Arc::new(DynamicGate::new(1)),
                probe_delay: Duration::ZERO,
                cancel_on_first_scrape: None,
            }
        }

        fn maybe_notify(&self, queued: &QueuedMetadataItem, phase: &'static str) {
            if !queued.is_new {
                return;
            }
            let entity_id = self
                .rows
                .lock()
                .unwrap()
                .get(&queued.id)
                .map(|row| row.entity_id);
            if let Some(entity_id) = entity_id
                && lock_unpoisoned(&self.tracking).claim_notification(entity_id)
            {
                self.notified_events
                    .lock()
                    .unwrap()
                    .push((entity_id, phase));
            }
        }
    }

    impl MediaPhaseOps for MockPostScan {
        type Row = MockRow;

        fn preload(
            &self,
            batch: &[QueuedMetadataItem],
        ) -> impl std::future::Future<Output = HashMap<i64, Self::Row>> + Send {
            self.preload_calls.fetch_add(1, Ordering::Relaxed);
            let rows = self.rows.lock().unwrap();
            let snapshot = batch
                .iter()
                .filter_map(|item| {
                    rows.get(&item.id).map(|row| {
                        (
                            item.id,
                            MockRow {
                                entity_id: row.entity_id,
                                scraped: row.scraped,
                            },
                        )
                    })
                })
                .collect();
            async move { snapshot }
        }

        async fn run_phase1_item(
            self: Arc<Self>,
            queued: QueuedMetadataItem,
            _preloaded_row: Option<Self::Row>,
        ) {
            let active = self.active_scrapes.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_scrape_concurrency
                .fetch_max(active, Ordering::AcqRel);
            if queued.id <= 3
                && let Some(barrier) = self.scrape_barrier.as_ref()
            {
                barrier.wait().await;
            }
            if let Some(row) = self.rows.lock().unwrap().get_mut(&queued.id) {
                row.scraped = true;
            }
            self.scraped_ids.lock().unwrap().push(queued.id);
            self.timeline.lock().unwrap().push("scrape");
            self.maybe_notify(&queued, "phase1");
            if let Some(cancel_tx) = self.cancel_on_first_scrape.as_ref() {
                let _ = cancel_tx.send(true);
            }
            self.active_scrapes.fetch_sub(1, Ordering::AcqRel);
        }

        fn on_phase1_complete(
            &self,
        ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
            self.timeline.lock().unwrap().push("publish");
            async { Ok(()) }
        }

        async fn run_phase2_item(
            self: Arc<Self>,
            queued: QueuedMetadataItem,
            preloaded_row: Option<Self::Row>,
        ) {
            let _permit = self.probe_gate.acquire().await;
            let active = self.active_probes.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_probe_concurrency
                .fetch_max(active, Ordering::AcqRel);
            if !self.probe_delay.is_zero() {
                tokio::time::sleep(self.probe_delay).await;
            }
            if let Some(row) = preloaded_row {
                self.probed_saw_scraped.lock().unwrap().push(row.scraped);
            }
            self.probed_ids.lock().unwrap().push(queued.id);
            self.timeline.lock().unwrap().push("probe");
            if !self.refresh_metadata {
                self.maybe_notify(&queued, "phase2");
            }
            self.active_probes.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn queued_episode(id: i64, is_new: bool) -> QueuedMetadataItem {
        QueuedMetadataItem {
            id,
            name: format!("Episode {id}"),
            item_type: "Episode".into(),
            is_new,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn probe_and_sidecar_work_do_not_schedule_provider_scrapes() -> anyhow::Result<()> {
        let mut probe = queued_episode(1, false);
        probe.metadata = MetadataPlan::Skip;
        let mut local = queued_episode(2, false);
        local.metadata = MetadataPlan::LocalSidecars;
        local.nfo_path = Some("episode.nfo".into());
        local.probe = ProbePlan::Skip;
        assert!(!probe.needs_durable_scrape(true));
        assert!(!local.needs_durable_scrape(true));
        let ops = Arc::new(MockPostScan::new(true, &[(1, 100), (2, 200)], &[]));
        run_two_phase_media(
            &ops,
            &[probe, local],
            None,
            MediaPipelineConfig {
                refresh_metadata: true,
                metadata_scrape_concurrency: 2,
                media_info_concurrency: 1,
            },
            None,
        )
        .await?;
        assert_eq!(*ops.scraped_ids.lock().unwrap(), [2]);
        assert_eq!(*ops.probed_ids.lock().unwrap(), [1]);
        Ok(())
    }

    #[tokio::test]
    async fn phase1_scrapes_concurrently_before_probes_without_being_throttled_by_probe_gate()
    -> anyhow::Result<()> {
        let items: Vec<_> = (1..=6).map(|id| queued_episode(id, true)).collect();
        let entities: Vec<_> = (1..=6).map(|id| (id, id * 10)).collect();
        let mut mock = MockPostScan::new(true, &entities, &[10, 20, 30, 40, 50, 60]);
        mock.scrape_barrier = Some(Arc::new(Barrier::new(3)));
        mock.probe_delay = Duration::from_millis(5);
        let ops = Arc::new(mock);

        tokio::time::timeout(
            Duration::from_secs(5),
            run_two_phase_media(
                &ops,
                &items,
                None,
                MediaPipelineConfig {
                    refresh_metadata: true,
                    metadata_scrape_concurrency: 3,
                    media_info_concurrency: 1,
                },
                None,
            ),
        )
        .await??;

        // Metadata scraping ran 3-way parallel despite media_info_concurrency=1 & probe_gate=1.
        assert_eq!(ops.max_scrape_concurrency.load(Ordering::Relaxed), 3);
        assert_eq!(ops.max_probe_concurrency.load(Ordering::Relaxed), 1);
        // Phase 2 reloaded fresh rows updated by Phase 1.
        assert_eq!(ops.preload_calls.load(Ordering::Relaxed), 2);
        assert_eq!(*ops.probed_saw_scraped.lock().unwrap(), vec![true; 6]);
        // Strict phase ordering: all scrapes -> publish -> all probes.
        let timeline = ops.timeline.lock().unwrap().clone();
        assert_eq!(
            timeline,
            vec![
                "scrape", "scrape", "scrape", "scrape", "scrape", "scrape", "publish", "probe",
                "probe", "probe", "probe", "probe", "probe",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn spool_backed_two_phase_pipeline_preserves_all_items_across_both_phases()
    -> anyhow::Result<()> {
        let total = MAX_IN_MEMORY_METADATA_ITEMS + 7;
        let mut queue = MetadataWorkQueue::new(false);
        let mut entities = Vec::with_capacity(total);
        for index in 1..=total {
            let id = index as i64;
            queue.push(queued_episode(id, false)).await?;
            entities.push((id, id));
        }
        let work = queue.finish().await?;
        assert!(work.spool.is_some());
        assert_eq!(work.media_items.len(), 7);

        let ops = Arc::new(MockPostScan::new(true, &entities, &[]));
        run_two_phase_media(
            &ops,
            &work.media_items,
            work.spool,
            MediaPipelineConfig {
                refresh_metadata: true,
                metadata_scrape_concurrency: 4,
                media_info_concurrency: 2,
            },
            None,
        )
        .await?;

        let mut scraped = ops.scraped_ids.lock().unwrap().clone();
        let mut probed = ops.probed_ids.lock().unwrap().clone();
        scraped.sort_unstable();
        probed.sort_unstable();
        let expected: Vec<i64> = (1..=total as i64).collect();
        assert_eq!(scraped, expected);
        assert_eq!(probed, expected);
        assert_eq!(ops.probed_saw_scraped.lock().unwrap().len(), total);
        assert!(ops.probed_saw_scraped.lock().unwrap().iter().all(|v| *v));
        Ok(())
    }

    #[tokio::test]
    async fn new_item_notification_fires_once_per_entity_with_or_without_metadata_refresh()
    -> anyhow::Result<()> {
        // Items 1 & 2 share canonical entity 100 (multi-version), item 3 is new entity 200,
        // item 4 is existing (is_new=false), item 5 is new version bound to pre-existing entity 400.
        let items = vec![
            queued_episode(1, true),
            queued_episode(2, true),
            queued_episode(3, true),
            queued_episode(4, false),
            queued_episode(5, true),
        ];
        let entities = [(1, 100), (2, 100), (3, 200), (4, 300), (5, 400)];
        let new_entities = [100, 200, 300];

        for refresh_metadata in [true, false] {
            let ops = Arc::new(MockPostScan::new(
                refresh_metadata,
                &entities,
                &new_entities,
            ));
            run_two_phase_media(
                &ops,
                &items,
                None,
                MediaPipelineConfig {
                    refresh_metadata,
                    metadata_scrape_concurrency: 3,
                    media_info_concurrency: 1,
                },
                None,
            )
            .await?;

            let mut notified = ops.notified_events.lock().unwrap().clone();
            notified.sort_unstable();
            let expected_phase = if refresh_metadata { "phase1" } else { "phase2" };
            assert_eq!(notified, vec![(100, expected_phase), (200, expected_phase)]);
            assert_eq!(
                ops.scraped_ids.lock().unwrap().len(),
                if refresh_metadata { 5 } else { 0 }
            );
            assert_eq!(ops.probed_ids.lock().unwrap().len(), 5);
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_during_phase1_skips_phase2() -> anyhow::Result<()> {
        let items: Vec<_> = (1..=4).map(|id| queued_episode(id, true)).collect();
        let entities: Vec<_> = (1..=4).map(|id| (id, id)).collect();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut mock = MockPostScan::new(true, &entities, &[1, 2, 3, 4]);
        mock.cancel_on_first_scrape = Some(cancel_tx);
        let ops = Arc::new(mock);

        run_two_phase_media(
            &ops,
            &items,
            None,
            MediaPipelineConfig {
                refresh_metadata: true,
                metadata_scrape_concurrency: 1,
                media_info_concurrency: 1,
            },
            Some(&cancel_rx),
        )
        .await?;

        assert!(!ops.scraped_ids.lock().unwrap().is_empty());
        assert!(ops.probed_ids.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn hierarchy_phases_scrape_series_in_parallel_before_parallel_seasons()
    -> anyhow::Result<()> {
        let interleaved = vec![
            QueuedMetadataItem {
                id: 1,
                name: "Show A".into(),
                item_type: "Series".into(),
                ..Default::default()
            },
            QueuedMetadataItem {
                id: 101,
                name: "Show A Season 1".into(),
                item_type: "Season".into(),
                ..Default::default()
            },
            QueuedMetadataItem {
                id: 2,
                name: "Show B".into(),
                item_type: "Series".into(),
                ..Default::default()
            },
            QueuedMetadataItem {
                id: 102,
                name: "Show B Season 1".into(),
                item_type: "Season".into(),
                ..Default::default()
            },
            QueuedMetadataItem {
                id: 3,
                name: "Show C".into(),
                item_type: "Series".into(),
                ..Default::default()
            },
            QueuedMetadataItem {
                id: 103,
                name: "Show C Season 1".into(),
                item_type: "Season".into(),
                ..Default::default()
            },
        ];
        let entities = [(1, 1), (2, 2), (3, 3), (101, 101), (102, 102), (103, 103)];
        let mut mock = MockPostScan::new(true, &entities, &[]);
        // Barrier(3) on ids 1..=3 proves all 3 Series run concurrently.
        mock.scrape_barrier = Some(Arc::new(Barrier::new(3)));
        let ops = Arc::new(mock);

        tokio::time::timeout(
            Duration::from_secs(5),
            run_hierarchy_phases(&ops, &interleaved, 3, None),
        )
        .await??;

        assert_eq!(ops.max_scrape_concurrency.load(Ordering::Relaxed), 3);
        let scraped = ops.scraped_ids.lock().unwrap().clone();
        assert_eq!(scraped.len(), 6);
        // Every Series (1, 2, 3) completed before any Season (101, 102, 103).
        assert!(
            scraped[..3].iter().all(|&id| id <= 3),
            "scraped={scraped:?}"
        );
        assert!(
            scraped[3..].iter().all(|&id| id >= 100),
            "scraped={scraped:?}"
        );
        Ok(())
    }
}
