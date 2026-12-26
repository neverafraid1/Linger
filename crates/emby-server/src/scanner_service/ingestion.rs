//! Bounded batch ingestion and metadata scheduling during a library scan.

use emby_core::state::AppState;
use emby_db::repo::items::{self, MediaItemInsert, ScannerMediaItemRow};
use emby_scanner::scanner::DiscoveredItem;
use serde_json::json;
use tracing::{debug, info, warn};

use super::{
    LibraryScan, MAX_LIBRARY_CHANGED_ITEM_IDS, ResolvedTvHierarchy, ScanChanges,
    TvScanHierarchyCache, build_external_subtitle_streams, existing_item_needs_metadata_refresh,
    invalidate_version_media_info, probe_metadata, remove_deleted_media_cache,
    resolve_tv_episode_hierarchy,
};
use crate::media_parser::*;
use crate::metadata_queue::*;
use crate::mount_guard::ScanReadError;

pub(super) struct ScanIngestion {
    // A sorted vector avoids retaining an additional hash table for full scans.
    pub(super) scanned_paths: Vec<String>,
    pub(super) changes: ScanChanges,
    pub(super) new_items: MetadataWorkQueue,
    pub(super) errors: Vec<String>,
    skipped_roots: std::collections::HashSet<std::path::PathBuf>,
    tv_cache: TvScanHierarchyCache,
}

impl ScanIngestion {
    pub(super) fn new(capture_previews: bool) -> Self {
        Self {
            scanned_paths: Vec::new(),
            changes: ScanChanges::default(),
            new_items: MetadataWorkQueue::new(capture_previews),
            errors: Vec::new(),
            skipped_roots: std::collections::HashSet::new(),
            tv_cache: TvScanHierarchyCache::default(),
        }
    }

    pub(super) async fn ingest_batch(
        &mut self,
        scan: &LibraryScan,
        discovered_batch: &mut Vec<DiscoveredItem>,
    ) -> anyhow::Result<()> {
        let batch_paths = discovered_batch
            .iter()
            .map(|item| item.media_path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let mut existing_by_path =
            items::get_scanner_items_by_paths(&scan.state.db, scan.lib.id, &batch_paths)
                .await?
                .into_iter()
                .map(|item| (item.path.clone(), item))
                .collect::<std::collections::HashMap<_, _>>();
        let mut batch_seen = std::collections::HashSet::with_capacity(discovered_batch.len());
        for (discovered, path_str) in discovered_batch.drain(..).zip(&batch_paths) {
            if !batch_seen.insert(path_str) {
                continue;
            }
            let path = &discovered.media_path;
            if self.skipped_roots.iter().any(|root| path.starts_with(root)) {
                continue;
            }
            if super::path_backed_off(&scan.protection, path) {
                let root = super::scan_root_for_path(&scan.library_paths, path);
                self.skipped_roots.insert(root.to_path_buf());
                self.errors
                    .push(format!("Mount backoff during scan of {}", path.display()));
                continue;
            }
            self.scanned_paths.push(path_str.clone());
            let existing = existing_by_path.remove(path_str);
            if existing
                .as_ref()
                .is_some_and(|row| super::is_directory_container(&row.r#type))
            {
                self.errors
                    .push(format!("Media path conflicts with a container: {path_str}"));
                continue;
            }
            if let Err(error) = self.ingest_item(scan, discovered, existing).await {
                let Some(failure) = error.downcast_ref::<ScanReadError>() else {
                    return Err(error);
                };
                if failure.error.kind() == std::io::ErrorKind::TimedOut {
                    let root = super::scan_root_for_path(&scan.library_paths, &failure.path);
                    super::record_mount_failure(&scan.protection, root);
                    self.skipped_roots.insert(root.to_path_buf());
                }
                self.errors.push(failure.to_string());
            }
        }
        Ok(())
    }

    async fn ingest_item(
        &mut self,
        scan: &LibraryScan,
        discovered: DiscoveredItem,
        existing: Option<ScannerMediaItemRow>,
    ) -> anyhow::Result<()> {
        let raw_file_stem = discovered
            .media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown");
        let is_strm = emby_scanner::formats::is_strm_file(&discovered.media_path);
        // A number of importers write URL-escaped remote filenames as the
        // `.strm` filename. Decode that *display* value before parsing it,
        // but keep the filesystem path and target URL entirely verbatim.
        let file_stem = strm_display_file_stem(raw_file_stem, is_strm);
        let resolved_strm_target = if is_strm {
            let Some(source) = read_resolved_strm_source(&discovered.media_path).await? else {
                return Ok(());
            };
            Some(source.as_ffmpeg_input())
        } else {
            None
        };
        // Finish filesystem-dependent identity checks before changing streams,
        // invalidating a source or replacing a row with the wrong type.
        let tv = if scan.lib.r#type == "tvshows" {
            let indexed = existing.as_ref().is_some_and(|row| row.r#type == "Episode");
            let enqueue = if indexed {
                scan.refresh_metadata
            } else {
                !scan.skip_enrichment
            };
            Some(
                resolve_tv_episode_hierarchy(
                    scan,
                    &file_stem,
                    &discovered.media_path,
                    enqueue,
                    indexed,
                    &mut self.tv_cache,
                    &mut self.new_items,
                )
                .await?,
            )
        } else {
            None
        };

        let replace_id = match existing {
            Some(mut existing) if tv.is_none() || existing.r#type == "Episode" => {
                let source_change = Self::refresh_source(
                    scan,
                    &discovered,
                    &mut existing,
                    resolved_strm_target.as_deref(),
                )
                .await?;
                return self
                    .update_existing(scan, &discovered, existing, &file_stem, source_change, tv)
                    .await;
            }
            Some(existing) if !scan.delete_settings_ready => {
                warn!(
                    id = existing.id,
                    "Deferring TV item replacement until settings load"
                );
                return Ok(());
            }
            Some(existing) => {
                warn!(
                    "Rebuilding TV library item with wrong type: {} was {}",
                    existing.name, existing.r#type
                );
                Some(existing.id)
            }
            None => None,
        };
        self.insert_new(
            scan,
            discovered,
            file_stem,
            tv,
            resolved_strm_target,
            replace_id,
        )
        .await
    }

    async fn refresh_source(
        scan: &LibraryScan,
        discovered: &DiscoveredItem,
        existing: &mut ScannerMediaItemRow,
        resolved_strm_target: Option<&str>,
    ) -> anyhow::Result<SourceChange> {
        let state = &scan.state;
        if let Some(strm_target) = resolved_strm_target {
            let change = SourceChange::for_strm(existing.strm_target.as_deref(), strm_target);
            if let Some(decoded_name) = decode_percent_encoded_display_text(&existing.name) {
                items::update_scanned_display_name(&state.db, existing.id, &decoded_name).await?;
                info!(
                    "Decoded URL-escaped STRM display name: '{}' -> '{}'",
                    existing.name, decoded_name
                );
                existing.name = decoded_name;
                if change == SourceChange::Unchanged {
                    return Ok(SourceChange::Updated);
                }
            }
            match change {
                SourceChange::Unchanged => return Ok(change),
                SourceChange::Updated => {
                    items::update_strm_target(&state.db, existing.id, strm_target).await?
                }
                SourceChange::Replaced => {
                    invalidate_version_media_info(
                        state,
                        existing.id,
                        &discovered.media_path,
                        Some(strm_target),
                    )
                    .await?;
                    existing.size = None;
                }
            }
            existing.strm_target = Some(strm_target.to_owned());
            info!(item_id = existing.id, ?change, target = %media_target_for_log(strm_target), "Updated STRM target");
            return Ok(change);
        }
        if media_streams_are_missing(&existing.media_streams) {
            return Ok(SourceChange::Unchanged);
        }
        Self::refresh_local_size(state, discovered, existing).await
    }

    // In-place upgrades at the same path invalidate technical streams and preview caches.
    async fn refresh_local_size(
        state: &AppState,
        discovered: &DiscoveredItem,
        existing: &ScannerMediaItemRow,
    ) -> anyhow::Result<SourceChange> {
        let Some(stored_size) = existing.size.filter(|s| *s > 0) else {
            return Ok(SourceChange::Unchanged);
        };
        let meta = probe_metadata(&discovered.media_path)
            .await
            .map_err(|error| ScanReadError::new(&discovered.media_path, error))?;
        if !meta.is_file()
            || !i64::try_from(meta.len()).is_ok_and(|size| size > 0 && size != stored_size)
        {
            return Ok(SourceChange::Unchanged);
        }
        invalidate_version_media_info(state, existing.id, &discovered.media_path, None).await?;
        info!(
            item_id = %existing.id,
            path = %discovered.media_path.display(),
            stored_size,
            disk_size = meta.len(),
            "Local media file size changed, invalidated stored media info and preview caches"
        );
        Ok(SourceChange::Replaced)
    }

    async fn update_existing(
        &mut self,
        scan: &LibraryScan,
        discovered: &DiscoveredItem,
        existing: ScannerMediaItemRow,
        file_stem: &str,
        source_change: SourceChange,
        tv: Option<ResolvedTvHierarchy>,
    ) -> anyhow::Result<()> {
        let state = &scan.state;
        let opts = &scan.opts;
        // Technical invalidation retains external streams in the database.
        // Compare the original projection even when the media content changed.
        let siblings = build_external_subtitle_streams(&discovered.subtitle_paths, file_stem);
        let content_changed = source_change == SourceChange::Replaced;
        let subtitles_changed = existing
            .sync_external_subtitles(&state.db, &siblings, &scan.managed_subtitles_dir)
            .await?;
        let (episode_identity_reset, touched_tv_series, requeue_name, requeue_year, requeue_type) =
            if let Some(tv) = tv {
                let parsed_episode_name = tv
                    .episode
                    .episode_title
                    .clone()
                    .unwrap_or_else(|| file_stem.to_string());
                let managed_extra_patch =
                    tv_display_names(&tv.series_display_name, &tv.season_display_name);
                let extra_managed_differs = existing.extra_data.get("SeriesName")
                    != managed_extra_patch.get("SeriesName")
                    || existing.extra_data.get("SeasonName")
                        != managed_extra_patch.get("SeasonName");
                let needs_structure_update = existing.parent_id != Some(tv.season.id)
                    || existing.series_id != Some(tv.series.id)
                    || existing.season_id != Some(tv.season.id)
                    || existing.index_number != tv.episode.episode_number
                    || existing.parent_index_number != tv.episode.season_number
                    || extra_managed_differs;
                let structure_update = if needs_structure_update {
                    items::update_tv_episode_structure(
                        &state.db,
                        existing.id,
                        tv.season.id,
                        tv.series.id,
                        tv.season.id,
                        tv.episode.episode_number,
                        tv.episode.season_number,
                        &managed_extra_patch,
                    )
                    .await?
                } else {
                    items::EpisodeStructureUpdate::Unchanged
                };
                (
                    structure_update == items::EpisodeStructureUpdate::IdentityReset,
                    Some((tv.series.id, needs_structure_update)),
                    parsed_episode_name,
                    tv.episode.year,
                    "Episode".to_string(),
                )
            } else {
                (
                    false,
                    None,
                    existing.name.clone(),
                    existing.production_year,
                    existing.r#type.clone(),
                )
            };

        if subtitles_changed
            || source_change != SourceChange::Unchanged
            || touched_tv_series.is_some_and(|(_, changed)| changed)
        {
            self.changes.updated_count += 1;
            if self.changes.updated_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                self.changes.updated_ids.push(existing.id);
            }
        }

        // 未刮削、未探测、集号/父剧变更拆分，或配置要求的封面仍缺失时重新入队。
        // ProviderIds 只能说明识别成功，不能说明图片下载也已完成。
        let has_sibling_sidecar = scan.enhancements.prefer_strm_mediainfo_sidecar
            && discovered.mediainfo_sidecar_path.is_some();
        let has_central_sidecar =
            scan.enhancements.prefer_strm_mediainfo_sidecar && scan.central_mediainfo_dir_exists;
        let has_offline_sidecar = has_sibling_sidecar || has_central_sidecar;
        let not_scraped = episode_identity_reset || existing.provider_ids == serde_json::json!({});
        let not_probed = media_info_requires_background_probe(
            &existing.media_streams,
            existing.strm_target.as_deref(),
            scan.enhancements.extract_remote_strm_media_info,
            has_offline_sidecar,
        );
        let missing_images = episode_identity_reset
            || item_needs_image_scrape_with_backdrops(
                &existing.r#type,
                Some(discovered.media_path.as_path()),
                &existing.image_tags,
                &existing.backdrop_image_tags,
                opts,
                &discovered.image_paths,
            );
        let missing_tvdb_crosswalk = item_needs_tvdb_crosswalk(
            &existing.r#type,
            &existing.provider_ids,
            opts,
            scan.tvdb_available,
        );
        // A replacement cannot reuse its old sidecar. For unchanged media,
        // both sibling and central offline mediainfo sidecars remain usable
        // under `ProbePlan::Resolve` even when live stream probing is disabled.
        let probe = match (content_changed, scan.extract_media_info) {
            (true, true) => ProbePlan::Live,
            (false, _) if not_probed && (scan.extract_media_info || has_offline_sidecar) => {
                ProbePlan::Resolve
            }
            _ => ProbePlan::Skip,
        };
        let needs_metadata = episode_identity_reset
            || existing_item_needs_metadata_refresh(
                scan.is_incremental_scan,
                not_scraped,
                missing_images,
                missing_tvdb_crosswalk,
                discovered.nfo_path.is_some(),
                !discovered.image_paths.is_empty(),
            );
        let (changed_nfo, changed_images) = super::hierarchy::changed_assets(
            scan,
            discovered.nfo_path.as_ref(),
            &discovered.image_paths,
        );
        let metadata = match (scan.refresh_metadata, needs_metadata) {
            (true, true) => MetadataPlan::Scrape,
            (true, false) if changed_nfo.is_some() || !changed_images.is_empty() => {
                MetadataPlan::LocalSidecars
            }
            _ => MetadataPlan::Skip,
        };
        if let Some((series_id, needs_structure_update)) = touched_tv_series
            && (needs_structure_update || content_changed || probe != ProbePlan::Skip)
        {
            self.changes.touched_series_ids.insert(series_id);
        }
        if probe != ProbePlan::Skip || metadata != MetadataPlan::Skip {
            debug!(
                item_id = existing.id,
                ?metadata,
                ?probe,
                "Re-queuing existing item: {}",
                existing.name
            );
            let (nfo_path, image_paths) = match metadata {
                MetadataPlan::Skip => (None, Vec::new()),
                MetadataPlan::LocalSidecars => (changed_nfo, changed_images.clone()),
                MetadataPlan::Scrape => {
                    (discovered.nfo_path.clone(), discovered.image_paths.clone())
                }
            };
            self.new_items
                .push(QueuedMetadataItem {
                    id: existing.id,
                    name: requeue_name,
                    year: requeue_year,
                    item_type: requeue_type,
                    media_path: Some(discovered.media_path.clone()),
                    nfo_path,
                    replace_local_image_paths: changed_images,
                    image_paths,
                    mediainfo_sidecar_path: discovered.mediainfo_sidecar_path.clone(),
                    sibling_sidecar_checked: true,
                    probe,
                    metadata,
                    ..Default::default()
                })
                .await?;
        }
        Ok(())
    }

    async fn insert_new(
        &mut self,
        scan: &LibraryScan,
        discovered: DiscoveredItem,
        file_stem: String,
        tv: Option<ResolvedTvHierarchy>,
        resolved_strm_target: Option<String>,
        replace_id: Option<i64>,
    ) -> anyhow::Result<()> {
        let state = &scan.state;
        let lib = &scan.lib;
        let parsed_file_name = parse_media_name(&file_stem);
        let movie_folder = (lib.r#type == "movies")
            .then(|| movie_folder_context(&discovered.media_path, &scan.library_paths, &file_stem))
            .flatten();
        // Keep the STRM file path for reconciliation and the resolved target for playback.
        let (strm_target, container, size) = if let Some(real_path) = resolved_strm_target {
            debug!(
                "STRM: {} → {}",
                discovered.media_path.display(),
                media_target_for_log(&real_path)
            );
            // Emby treats a .strm item as a STRM container entry. It keeps
            // the target URL/path for playback, but does not derive the
            // item's media info from the target file.
            (Some(real_path), Some("strm".into()), Some(0))
        } else {
            let container = discovered
                .media_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase());
            let size = probe_metadata(&discovered.media_path)
                .await
                .map_err(|error| ScanReadError::new(&discovered.media_path, error))?
                .len() as i64;
            (None, container, Some(size))
        };

        let mut parent_id = None;
        let mut series_id = None;
        let mut season_id = None;
        let mut index_number = None;
        let mut parent_index_number = None;
        let (name, year, item_type, extra_data) = if let Some(tv) = tv {
            parent_id = Some(tv.season.id);
            series_id = Some(tv.series.id);
            season_id = Some(tv.season.id);
            index_number = tv.episode.episode_number;
            parent_index_number = tv.episode.season_number;
            (
                tv.episode
                    .episode_title
                    .unwrap_or_else(|| file_stem.to_string()),
                tv.episode.year,
                "Episode".to_string(),
                tv_display_names(&tv.series_display_name, &tv.season_display_name),
            )
        } else {
            let item_type = match lib.r#type.as_str() {
                "movies" => "Movie",
                _ => "Video",
            };
            let (name, year) = movie_folder
                .as_ref()
                .map(|context| (context.name.clone(), context.year))
                .unwrap_or(parsed_file_name);
            (name, year, item_type.to_string(), json!({}))
        };

        let external_subtitle_streams =
            build_external_subtitle_streams(&discovered.subtitle_paths, &file_stem);
        let row = MediaItemInsert {
            name: name.clone(),
            sort_name: Some(name.to_lowercase()),
            item_type: item_type.to_string(),
            library_id: lib.id,
            parent_id,
            series_id,
            season_id,
            index_number,
            parent_index_number,
            // path 始终存文件系统路径（strm 文件路径 / 普通媒体文件路径）
            // 用于去重检测和删除检测，保证与 scanned_paths 一致
            path: Some(discovered.media_path.to_string_lossy().into_owned()),
            production_year: year,
            date_created: chrono::Utc::now(),
            container,
            size,
            is_folder: false,
            media_streams: serde_json::Value::Array(external_subtitle_streams),
            // strm 的真实路径/URL 存入强类型 strm_target 列，播放时读取
            strm_target,
            source_group: movie_folder.map(|context| context.source_group),
            extra_data,
            ..MediaItemInsert::empty_json_defaults()
        };

        let (id, entity_id, created_new_entity) = match replace_id {
            Some(old_id) => {
                let (id, entity_id, created, cleanup) =
                    items::replace_version_with_insert(&state.db, old_id, &row).await?;
                remove_deleted_media_cache(state, &cleanup).await;
                (id, entity_id, created)
            }
            None => items::insert_with_status(&state.db, &row).await?,
        };
        self.changes.inserted += 1;
        if let Some(sid) = series_id {
            self.changes.touched_series_ids.insert(sid);
        }
        if self.changes.inserted_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
            self.changes.inserted_ids.push(id);
        }
        let is_playable_media = matches!(item_type.as_str(), "Movie" | "Episode");
        if created_new_entity && is_playable_media {
            self.changes.new_entity_ids.insert(entity_id);
        }
        debug!("Added: {} ({})", name, id);
        if scan.skip_enrichment {
            if created_new_entity && is_playable_media && !state.is_library_import_active(lib.id) {
                self.changes.skip_enrichment_new_ids.push(id);
            }
        } else {
            self.new_items
                .push(QueuedMetadataItem {
                    id,
                    name,
                    year,
                    item_type,
                    media_path: Some(discovered.media_path.clone()),
                    nfo_path: discovered.nfo_path.clone(),
                    image_paths: discovered.image_paths.clone(),
                    mediainfo_sidecar_path: discovered.mediainfo_sidecar_path.clone(),
                    sibling_sidecar_checked: true,
                    is_new: is_playable_media,
                    ..Default::default()
                })
                .await?;
        }
        Ok(())
    }
}
