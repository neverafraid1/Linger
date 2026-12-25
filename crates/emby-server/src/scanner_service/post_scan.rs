//! Background probe, scrape and notification work after scan reconciliation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use emby_app::metadata_scrape::{ScrapeMode, ScrapeRequest};
use emby_core::concurrency::until_cancelled;
use emby_db::models::MediaItemRow;
use emby_db::repo::items;
use emby_metadata::scraper::ScrapeOutcome;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::{LibraryScan, ScanChanges, scan_is_cancelled};
use crate::media_parser::media_info_requires_background_probe;
use crate::metadata_queue::{MetadataWork, QueuedMetadataItem, scrape_options_for_item};
use crate::mount_guard::library_option_bool;
use crate::{intro_detection, video_previews};

struct PostScan {
    scan: LibraryScan,
    defer_movie_collection_sync: bool,
    touched_tmdb_collections: tokio::sync::Mutex<HashMap<String, Option<String>>>,
    metadata_updated: AtomicBool,
    new_entity_ids: HashSet<i64>,
    notified_new_entities: std::sync::Mutex<HashSet<i64>>,
}

impl LibraryScan {
    pub(super) async fn enrich(
        self,
        changes: ScanChanges,
        work: Option<MetadataWork>,
    ) -> anyhow::Result<()> {
        let Some(work) = work else {
            if !self.is_incremental_scan || !changes.touched_series_ids.is_empty() {
                self.detect_markers(&changes.touched_series_ids).await;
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
            new_entity_ids: changes.new_entity_ids,
            notified_new_entities: Default::default(),
        });
        post.process_work(work).await?;
        post.scan.detect_markers(&changes.touched_series_ids).await;
        // Make the results of all post-scan work visible to clients at once.
        post.scan.state.invalidate_media_read_cache().await;
        Ok(())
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

impl PostScan {
    async fn process_work(self: &Arc<Self>, mut work: MetadataWork) -> anyhow::Result<()> {
        let state = &self.scan.state;
        let cancel_rx = &self.scan.cancel_rx;
        let lock = crate::metadata_resume::LIBRARY_SCRAPES.lock_for(self.scan.lib.id);
        let mut persisted_scrapes = false;
        let guard = if self.scan.refresh_metadata {
            let Some(guard) = until_cancelled(cancel_rx.as_ref(), lock.lock()).await else {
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
            persisted_scrapes = true;
            Some(guard)
        } else {
            None
        };
        self.process_hierarchy(&work.hierarchy_items).await;
        let media_result = self.process_media(work.media_items, work.spool).await;
        drop(guard);
        if persisted_scrapes {
            // Wake the event-driven resume worker AFTER releasing `LIBRARY_SCRAPES`
            // so any remaining queued items are resumed immediately without hitting
            // the lock and sleeping through a busy-retry interval.
            state.notify_scrape_queue();
        }
        media_result?;
        if self.metadata_updated.load(Ordering::Relaxed) {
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
        // Resolve series provider IDs before processing seasons and episodes.
        for chunk in hierarchy_items.chunks(256) {
            if scan_is_cancelled(&self.scan.cancel_rx) {
                break;
            }
            let mut preloaded = self.preload(chunk).await;
            for queued in chunk {
                if scan_is_cancelled(&self.scan.cancel_rx) {
                    return;
                }
                let row = preloaded.remove(&queued.id);
                Arc::clone(self).process_item(queued.clone(), row).await;
            }
        }
    }

    async fn process_media(
        self: &Arc<Self>,
        media_items: Vec<QueuedMetadataItem>,
        spool: Option<tokio::fs::File>,
    ) -> anyhow::Result<()> {
        let enhancements = &self.scan.enhancements;
        let cancel_rx = &self.scan.cancel_rx;
        let post_scan_task_concurrency = enhancements
            .media_info_concurrency
            .max(enhancements.metadata_scrape_concurrency)
            .clamp(1, 16);
        // Batch-load rows in chunks of 256 to eliminate per-item
        // `get_by_id` round trips while keeping the live task set bounded.
        const POST_SCAN_LOAD_CHUNK: usize = 256;
        let mut processing_tasks = JoinSet::new();
        let mut pending_batch: Vec<QueuedMetadataItem> = Vec::with_capacity(POST_SCAN_LOAD_CHUNK);
        let mut spool_lines = spool.map(|file| BufReader::new(file).lines());
        let mut media_iter = media_items.into_iter();
        let mut source_exhausted = false;

        while !source_exhausted && !scan_is_cancelled(cancel_rx) {
            while pending_batch.len() < POST_SCAN_LOAD_CHUNK {
                if let Some(lines) = spool_lines.as_mut() {
                    if let Some(line) = lines.next_line().await? {
                        let queued: QueuedMetadataItem = serde_json::from_str(&line)?;
                        pending_batch.push(queued);
                        continue;
                    }
                    spool_lines = None;
                }
                if let Some(queued) = media_iter.next() {
                    pending_batch.push(queued);
                } else {
                    source_exhausted = true;
                    break;
                }
            }
            if pending_batch.is_empty() || scan_is_cancelled(cancel_rx) {
                break;
            }
            let mut preloaded = self.preload(&pending_batch).await;
            for queued in pending_batch.drain(..) {
                if scan_is_cancelled(cancel_rx) {
                    break;
                }
                while processing_tasks.len() >= post_scan_task_concurrency {
                    if let Some(Err(error)) = processing_tasks.join_next().await {
                        warn!("Background library processing task failed: {error}");
                    }
                }
                let row = preloaded.remove(&queued.id);
                processing_tasks.spawn(Arc::clone(self).process_item(queued, row));
            }
        }
        while let Some(result) = processing_tasks.join_next().await {
            if let Err(error) = result {
                warn!("Background library processing task failed: {error}");
            }
        }
        Ok(())
    }

    async fn process_item(
        self: Arc<Self>,
        queued: QueuedMetadataItem,
        preloaded_row: Option<MediaItemRow>,
    ) {
        let pool = &self.scan.state.db;
        let cancel_rx = &self.scan.cancel_rx;
        if scan_is_cancelled(cancel_rx) {
            return;
        }
        let item_id = queued.id;
        let stored_row = match preloaded_row {
            Some(row) => row,
            None => match items::get_by_id(pool, item_id).await {
                Ok(Some(row)) => row,
                Ok(None) => {
                    warn!("Skipping background processing for missing item {item_id}");
                    return;
                }
                Err(error) => {
                    warn!("Cannot load item {item_id} for background processing: {error}");
                    return;
                }
            },
        };
        self.probe_item(&queued, &stored_row).await;
        if scan_is_cancelled(cancel_rx) {
            return;
        }
        if self.scan.refresh_metadata {
            self.scrape_item(&queued, &stored_row).await;
        }
        if !scan_is_cancelled(cancel_rx) && queued.is_new {
            self.notify_new_item(item_id, &queued.item_type).await;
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
        let has_sidecar_candidate = !queued.force_live_probe
            && enhancements.prefer_strm_mediainfo_sidecar
            && (queued.mediainfo_sidecar_path.is_some() || central_mediainfo_dir_exists);
        let needs_media_info = queued.force_live_probe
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
                prefer_sidecar: !queued.force_live_probe
                    && enhancements.prefer_strm_mediainfo_sidecar,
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
        outcome: emby_core::error::AppResult<Option<emby_media::probe::ResolvedProbe>>,
    ) {
        match outcome {
            Ok(Some(resolved)) => {
                if let Err(e) = items::persist_probed_media(
                    &self.scan.state.db,
                    item_id,
                    &resolved.result.to_db_fields(),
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
        let mut scrape_opts = scrape_options_for_item(&self.scan.opts, item_type);
        scrape_opts.library_name = Some(self.scan.lib.name.clone());
        scrape_opts.force_title_search = queued.force_title_search;
        scrape_opts.defer_collection_sync =
            defer_movie_collection_sync && item_type.eq_ignore_ascii_case("Movie");
        scrape_opts.replace_local_image_paths = queued.replace_local_image_paths.clone();
        let has_effective_remote = !queued.local_sidecar_only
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
        let scrape_mode = if queued.local_sidecar_only {
            scrape_opts.reuse_existing_canonical = false;
            scrape_opts.save_local_metadata = false;
            // Keep `replace_metadata = false` so partial NFO edits update present
            // fields without wiping previously scraped TMDB cast/genres/studios/tags.
            scrape_opts.replace_metadata = false;
            if queued.nfo_path.is_none() {
                scrape_opts.read_local_metadata = false;
            }
            ScrapeMode::Manual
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
        match request
            .run(state, scrape_mode, self.scan.cancel_rx.as_ref())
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
        if !matches!(item_type, "Movie" | "Episode")
            || state.webhook_tx.is_none()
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
        if self.new_entity_ids.contains(&final_entity_id) {
            let first_for_entity = self
                .notified_new_entities
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(final_entity_id);
            if first_for_entity {
                state.emit_webhook(emby_core::webhook::WebhookEvent::LibraryNew {
                    library_id,
                    item_ids: vec![item_id],
                });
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
