//! Bounded batch ingestion and metadata scheduling during a library scan.

use emby_core::state::AppState;
use emby_db::repo::items::{self, MediaItemInsert, ScannerMediaItemRow};
use emby_scanner::scanner::DiscoveredItem;
use serde_json::json;
use tracing::{debug, info, warn};

use super::{
    LibraryScan, MAX_LIBRARY_CHANGED_ITEM_IDS, ScanChanges, TvScanHierarchyCache,
    build_external_subtitle_streams, existing_external_subtitles_differ,
    existing_item_needs_metadata_refresh, invalidate_version_media_info, probe_metadata,
    remove_deleted_media_cache, resolve_tv_episode_hierarchy,
};
use crate::media_parser::*;
use crate::metadata_queue::*;

pub(super) struct ScanIngestion {
    // A sorted vector avoids retaining an additional hash table for full scans.
    pub(super) scanned_paths: Vec<String>,
    pub(super) changes: ScanChanges,
    pub(super) new_items: MetadataWorkQueue,
    tv_cache: TvScanHierarchyCache,
}

impl ScanIngestion {
    pub(super) fn new(capture_previews: bool) -> anyhow::Result<Self> {
        Ok(Self {
            scanned_paths: Vec::new(),
            changes: ScanChanges::default(),
            new_items: MetadataWorkQueue::new(capture_previews)?,
            tv_cache: TvScanHierarchyCache::default(),
        })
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
        for discovered in discovered_batch.drain(..) {
            let path_str = discovered.media_path.to_string_lossy().to_string();
            if !batch_seen.insert(path_str.clone()) {
                continue;
            }
            self.scanned_paths.push(path_str.clone());
            let existing = existing_by_path.remove(&path_str);
            self.ingest_item(scan, discovered, path_str, existing)
                .await?;
        }
        Ok(())
    }

    async fn ingest_item(
        &mut self,
        scan: &LibraryScan,
        discovered: DiscoveredItem,
        path_str: String,
        existing: Option<ScannerMediaItemRow>,
    ) -> anyhow::Result<()> {
        let raw_file_stem = discovered
            .media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown");
        let is_strm = is_strm_path(&path_str);
        // A number of importers write URL-escaped remote filenames as the
        // `.strm` filename. Decode that *display* value before parsing it,
        // but keep the filesystem path and target URL entirely verbatim.
        let file_stem = strm_display_file_stem(raw_file_stem, is_strm);
        let resolved_strm_source = if is_strm {
            read_resolved_strm_source(&discovered.media_path).await
        } else {
            None
        };
        let resolved_strm_target = resolved_strm_source
            .as_ref()
            .map(emby_media::strm::MediaSource::as_ffmpeg_input);

        if let Some(mut existing) = existing {
            let content_changed = Self::refresh_source(
                scan,
                &discovered,
                &mut existing,
                is_strm,
                resolved_strm_target.as_deref(),
            )
            .await?;
            if scan.lib.r#type != "tvshows" || existing.r#type == "Episode" {
                return self
                    .update_existing(scan, &discovered, existing, &file_stem, content_changed)
                    .await;
            }
            warn!(
                "Rebuilding TV library item with wrong type: {} was {}",
                existing.name, existing.r#type
            );
            let cleanup = items::delete(&scan.state.db, existing.id).await?;
            remove_deleted_media_cache(&scan.state, &cleanup).await;
        }
        self.insert_new(
            scan,
            discovered,
            path_str,
            file_stem,
            is_strm,
            resolved_strm_target,
        )
        .await
    }

    async fn refresh_source(
        scan: &LibraryScan,
        discovered: &DiscoveredItem,
        existing: &mut ScannerMediaItemRow,
        is_strm: bool,
        resolved_strm_target: Option<&str>,
    ) -> anyhow::Result<bool> {
        let state = &scan.state;
        if is_strm && let Some(decoded_name) = decode_percent_encoded_display_text(&existing.name) {
            items::update_scanned_display_name(&state.db, existing.id, &decoded_name).await?;
            info!(
                "Decoded URL-escaped STRM display name: '{}' -> '{}'",
                existing.name, decoded_name
            );
            existing.name = decoded_name;
        }
        if let Some(strm_target) = resolved_strm_target {
            let current_target = existing.strm_target.as_deref();
            let target_changed = current_target != Some(strm_target);
            let content_changed = strm_target_content_changed(current_target, strm_target);
            let patch_paths =
                |sources: &serde_json::Value| replace_media_source_paths(sources, strm_target);
            if target_changed || patch_paths(&existing.media_sources) != existing.media_sources {
                items::update_strm_target(&state.db, existing.id, strm_target, patch_paths).await?;
                existing.strm_target = Some(strm_target.to_string());
                info!(
                    "Updated STRM target/media source for '{}': {}",
                    existing.name,
                    media_target_for_log(strm_target)
                );
            }
            if content_changed {
                invalidate_version_media_info(state, existing.id, &discovered.media_path).await?;
                existing.media_streams = json!([]);
                existing.size = Some(0);
                info!(
                    item_id = %existing.id,
                    name = %existing.name,
                    "STRM target changed, invalidated stored media info and preview caches"
                );
            }
            return Ok(content_changed);
        }
        if is_strm || media_streams_are_missing(&existing.media_streams) {
            return Ok(false);
        }
        Self::refresh_local_size(state, discovered, existing).await
    }

    // In-place upgrades at the same path invalidate technical streams and preview caches.
    async fn refresh_local_size(
        state: &AppState,
        discovered: &DiscoveredItem,
        existing: &mut ScannerMediaItemRow,
    ) -> anyhow::Result<bool> {
        let Some(stored_size) = existing.size.filter(|s| *s > 0) else {
            return Ok(false);
        };
        let Ok(meta) = probe_metadata(&discovered.media_path).await else {
            return Ok(false);
        };
        if !meta.is_file()
            || !i64::try_from(meta.len()).is_ok_and(|size| size > 0 && size != stored_size)
        {
            return Ok(false);
        }
        invalidate_version_media_info(state, existing.id, &discovered.media_path).await?;
        existing.media_streams = json!([]);
        info!(
            item_id = %existing.id,
            path = %discovered.media_path.display(),
            stored_size,
            disk_size = meta.len(),
            "Local media file size changed, invalidated stored media info and preview caches"
        );
        Ok(true)
    }

    async fn update_existing(
        &mut self,
        scan: &LibraryScan,
        discovered: &DiscoveredItem,
        existing: ScannerMediaItemRow,
        file_stem: &str,
        content_changed: bool,
    ) -> anyhow::Result<()> {
        let state = &scan.state;
        let lib = &scan.lib;
        let opts = &scan.opts;
        // Synchronize sibling external subtitle additions/removals for
        // already-indexed media without disturbing embedded streams.
        let desired_external_subtitles =
            build_external_subtitle_streams(&discovered.subtitle_paths, file_stem);
        if existing_external_subtitles_differ(&existing.media_streams, &desired_external_subtitles)
            && items::sync_external_subtitles(&state.db, existing.id, &desired_external_subtitles)
                .await?
        {
            self.changes.updated_count += 1;
            if self.changes.updated_ids.len() < MAX_LIBRARY_CHANGED_ITEM_IDS {
                self.changes.updated_ids.push(existing.id);
            }
            debug!(
                item_id = %existing.id,
                name = %existing.name,
                "Synced external subtitle streams during library scan"
            );
        }
        let (episode_identity_reset, touched_tv_series, requeue_name, requeue_year, requeue_type) =
            if lib.r#type == "tvshows" {
                // Resolve by the freshly parsed directory identity
                // on every rescan. Reusing `existing.series_id`
                // blindly preserves historical parser mistakes and
                // leaves one physical show split across Series rows.
                let tv = resolve_tv_episode_hierarchy(
                    state,
                    lib.id,
                    opts,
                    file_stem,
                    &discovered.media_path,
                    &scan.library_paths,
                    scan.read_series_local_metadata,
                    scan.is_incremental_scan,
                    scan.refresh_metadata,
                    true,
                    &mut self.tv_cache,
                    &mut self.new_items,
                )
                .await?;
                let parsed_episode_name = tv
                    .episode
                    .episode_title
                    .clone()
                    .unwrap_or_else(|| file_stem.to_string());
                let managed_extra_patch = json!({
                    "SeriesName": tv.series_display_name,
                    "SeasonName": tv.season_display_name,
                });
                let extra_managed_differs = existing.extra_data.get("SeriesName")
                    != managed_extra_patch.get("SeriesName")
                    || existing.extra_data.get("SeasonName")
                        != managed_extra_patch.get("SeasonName");
                let needs_structure_update = existing.r#type != "Episode"
                    || existing.parent_id != Some(tv.season.id)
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

        // 未刮削、未探测、集号/父剧变更拆分，或配置要求的封面仍缺失时重新入队。
        // ProviderIds 只能说明识别成功，不能说明图片下载也已完成。
        let has_sibling_sidecar = scan.enhancements.prefer_strm_mediainfo_sidecar
            && discovered.mediainfo_sidecar_path.is_some();
        let has_sidecar_candidate = has_sibling_sidecar
            || (scan.extract_media_info
                && scan.enhancements.prefer_strm_mediainfo_sidecar
                && scan.central_mediainfo_dir_exists);
        let not_scraped = episode_identity_reset || existing.provider_ids == serde_json::json!({});
        let not_probed = media_info_requires_background_probe(
            &existing.media_streams,
            existing.strm_target.as_deref(),
            scan.enhancements.extract_remote_strm_media_info,
            has_sidecar_candidate,
        );
        let missing_images = episode_identity_reset
            || item_needs_image_scrape(
                &existing.r#type,
                &existing.image_tags,
                opts,
                &discovered.image_paths,
            );
        let missing_tvdb_crosswalk = item_needs_tvdb_crosswalk(
            &existing.r#type,
            &existing.provider_ids,
            opts,
            scan.tvdb_available,
        );
        let needs_probe = not_probed || content_changed;
        let wants_media_info = (scan.extract_media_info && needs_probe)
            || (has_sibling_sidecar
                && (media_streams_are_missing(&existing.media_streams) || content_changed));
        let needs_metadata = episode_identity_reset
            || existing_item_needs_metadata_refresh(
                scan.is_incremental_scan,
                not_scraped,
                missing_images,
                missing_tvdb_crosswalk,
                discovered.nfo_path.is_some(),
                !discovered.image_paths.is_empty(),
            );
        if let Some((series_id, needs_structure_update)) = touched_tv_series
            && (needs_structure_update || content_changed || wants_media_info)
        {
            self.changes.touched_series_ids.insert(series_id);
        }
        if wants_media_info || (scan.refresh_metadata && needs_metadata) {
            debug!("Re-queuing incomplete item: {}", existing.name);
            self.new_items
                .push(QueuedMetadataItem {
                    id: existing.id,
                    name: requeue_name,
                    year: requeue_year,
                    item_type: requeue_type,
                    media_path: Some(discovered.media_path.clone()),
                    nfo_path: discovered.nfo_path.clone(),
                    image_paths: discovered.image_paths.clone(),
                    mediainfo_sidecar_path: discovered.mediainfo_sidecar_path.clone(),
                    sibling_sidecar_checked: true,
                    force_live_probe: content_changed,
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
        path_str: String,
        file_stem: String,
        is_strm: bool,
        resolved_strm_target: Option<String>,
    ) -> anyhow::Result<()> {
        let state = &scan.state;
        let lib = &scan.lib;
        let opts = &scan.opts;
        let parsed_file_name = parse_media_name(&file_stem);
        let movie_folder = (lib.r#type == "movies")
            .then(|| movie_folder_context(&discovered.media_path, &scan.library_paths, &file_stem))
            .flatten();
        // Keep the STRM file path for reconciliation and the resolved target for playback.
        let (strm_target, container, size) = if is_strm {
            let Some(real_path) = resolved_strm_target else {
                return Ok(());
            };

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
                .map(|m| m.len() as i64)
                .ok();
            (None, container, size)
        };

        let mut parent_id = None;
        let mut series_id = None;
        let mut season_id = None;
        let mut index_number = None;
        let mut parent_index_number = None;
        let mut series_name_for_dto = None;
        let mut season_name_for_dto = None;
        let (name, year, item_type) = if lib.r#type == "tvshows" {
            let tv = resolve_tv_episode_hierarchy(
                state,
                lib.id,
                opts,
                &file_stem,
                &discovered.media_path,
                &scan.library_paths,
                scan.read_series_local_metadata,
                scan.is_incremental_scan,
                !scan.skip_enrichment,
                false,
                &mut self.tv_cache,
                &mut self.new_items,
            )
            .await?;
            parent_id = Some(tv.season.id);
            series_id = Some(tv.series.id);
            season_id = Some(tv.season.id);
            index_number = tv.episode.episode_number;
            parent_index_number = tv.episode.season_number;
            series_name_for_dto = Some(tv.series_display_name);
            season_name_for_dto = Some(tv.season_display_name);
            (
                tv.episode
                    .episode_title
                    .clone()
                    .unwrap_or_else(|| file_stem.to_string()),
                tv.episode.year,
                "Episode".to_string(),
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
            (name, year, item_type.to_string())
        };
        let mut extra_data = json!({});
        if let Some(obj) = extra_data.as_object_mut() {
            if let Some(series_name) = series_name_for_dto {
                obj.insert("SeriesName".into(), json!(series_name));
            }
            if let Some(season_name) = season_name_for_dto {
                obj.insert("SeasonName".into(), json!(season_name));
            }
        }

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
            path: Some(path_str),
            production_year: year,
            date_created: chrono::Utc::now(),
            container,
            size,
            is_folder: false,
            media_sources: json!([]),
            media_streams: serde_json::Value::Array(external_subtitle_streams),
            provider_ids: json!({}),
            image_tags: json!({}),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!([]),
            studios: json!([]),
            tags: json!([]),
            // strm 的真实路径/URL 存入强类型 strm_target 列，播放时读取
            strm_target,
            source_group: if item_type == "Episode" {
                None
            } else {
                movie_folder.map(|context| context.source_group)
            },
            extra_data,
            chapters: json!([]),
            external_urls: json!([]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            ..Default::default()
        };

        let (id, entity_id, created_new_entity) =
            items::insert_with_status(&state.db, &row).await?;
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
