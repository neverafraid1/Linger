//! Post-scan metadata work queue and TV series/season hierarchy resolution.

use std::path::{Path, PathBuf};

use emby_db::models::ScrapeQueueItem;
use emby_db::repo::items::MediaItemInsert;
use emby_db::repo::scrape_tracking::enqueue_scrape_queue_items;
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::mount_guard::{ScanReadError, probe_path_exists};

#[derive(Debug, Clone)]
pub(crate) struct HierarchyItem {
    pub(crate) id: i64,
    pub(crate) needs_scrape: bool,
    pub(crate) force_title_search: bool,
    pub(crate) display_name: Option<String>,
    pub(crate) image_tags: serde_json::Value,
    pub(crate) backdrop_image_tags: serde_json::Value,
    pub(crate) has_provider_ids: bool,
}

impl HierarchyItem {
    pub(crate) fn needs_metadata_or_artwork(
        &self,
        item_type: &str,
        lib_opts: &serde_json::Value,
        local_images: &[PathBuf],
        is_incremental_scan: bool,
    ) -> bool {
        self.needs_scrape
            || ((!is_incremental_scan || !local_images.is_empty())
                && item_needs_image_scrape_with_backdrops(
                    item_type,
                    None,
                    &self.image_tags,
                    &self.backdrop_image_tags,
                    lib_opts,
                    local_images,
                ))
    }
}

// Each axis is ordered by the work required. A duplicate queue entry
// upgrades either axis independently. Both plans survive a spill to disk.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) enum MetadataPlan {
    Skip,
    LocalSidecars,
    #[default]
    Scrape,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) enum ProbePlan {
    Skip,
    #[default]
    Resolve,
    Live,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct QueuedMetadataItem {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) year: Option<i32>,
    pub(crate) item_type: String,
    pub(crate) media_path: Option<PathBuf>,
    pub(crate) nfo_path: Option<PathBuf>,
    pub(crate) image_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) mediainfo_sidecar_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) sibling_sidecar_checked: bool,
    #[serde(default)]
    pub(crate) probe: ProbePlan,
    #[serde(default)]
    pub(crate) force_title_search: bool,
    #[serde(default)]
    pub(crate) is_new: bool,
    #[serde(default)]
    pub(crate) metadata: MetadataPlan,
    /// Specific local artwork paths reported changed by Watcher; ONLY these
    /// slots may overwrite an existing slot when their content hash differs.
    #[serde(default)]
    pub(crate) replace_local_image_paths: Vec<PathBuf>,
}

pub(crate) const MAX_IN_MEMORY_METADATA_ITEMS: usize = 2_048;

/// First scans can enqueue hundreds of thousands of rich metadata work items.
/// Keep hierarchy work in memory for ordering, but spill media-bearing work to
/// an anonymous temporary file once the bounded hot batch is full.
pub(crate) struct MetadataWorkQueue {
    pub(crate) hierarchy_items: Vec<QueuedMetadataItem>,
    pub(crate) hierarchy_indices: std::collections::HashMap<i64, usize>,
    pub(crate) media_items: Vec<QueuedMetadataItem>,
    pub(crate) media_indices: std::collections::HashMap<i64, usize>,
    pub(crate) spool: Option<tokio::fs::File>,
    pub(crate) spooled_items: usize,
    pub(crate) captured_ids: Option<Vec<i64>>,
}

pub(crate) struct MetadataWork {
    pub(crate) hierarchy_items: Vec<QueuedMetadataItem>,
    pub(crate) media_items: Vec<QueuedMetadataItem>,
    pub(crate) spool: Option<tokio::fs::File>,
    pub(crate) captured_ids: Option<Vec<i64>>,
}

impl QueuedMetadataItem {
    pub(crate) fn needs_durable_scrape(&self, has_sources: bool) -> bool {
        self.metadata == MetadataPlan::Scrape
            && (has_sources || self.nfo_path.is_some() || !self.image_paths.is_empty())
    }

    fn durable_scrape(&self, library_id: i64) -> ScrapeQueueItem {
        ScrapeQueueItem {
            item_id: self.id,
            library_id,
            name: self.name.clone(),
            item_type: self.item_type.clone(),
            production_year: self.year,
            media_path: self
                .media_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            nfo_path: self
                .nfo_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            image_paths: self
                .image_paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            force_title_search: self.force_title_search,
            is_new: self.is_new,
            ..Default::default()
        }
    }
}

impl MetadataWork {
    /// Persist the whole scan before the first provider call, including the
    /// cold portion of large scans. Rewind for normal probe/notification work.
    pub(crate) async fn persist_scrapes(
        &mut self,
        pool: &emby_db::PgPool,
        library_id: i64,
        has_sources: bool,
        cancel: Option<&watch::Receiver<bool>>,
    ) -> anyhow::Result<()> {
        let cancelled = || cancel.is_some_and(|rx| *rx.borrow());
        const BATCH: usize = 256;
        for chunk in self
            .hierarchy_items
            .chunks(BATCH)
            .chain(self.media_items.chunks(BATCH))
        {
            if cancelled() {
                return Ok(());
            }
            let items: Vec<_> = chunk
                .iter()
                .filter(|item| item.needs_durable_scrape(has_sources))
                .map(|item| item.durable_scrape(library_id))
                .collect();
            enqueue_scrape_queue_items(pool, &items).await?;
        }
        if let Some(file) = &mut self.spool {
            let mut lines = BufReader::new(&mut *file).lines();
            let mut batch = Vec::with_capacity(BATCH);
            while let Some(line) = lines.next_line().await? {
                if cancelled() {
                    return Ok(());
                }
                let item: QueuedMetadataItem = serde_json::from_str(&line)?;
                if item.needs_durable_scrape(has_sources) {
                    batch.push(item.durable_scrape(library_id));
                }
                if batch.len() == BATCH {
                    enqueue_scrape_queue_items(pool, &batch).await?;
                    batch.clear();
                }
            }
            enqueue_scrape_queue_items(pool, &batch).await?;
            file.rewind().await?;
        }
        Ok(())
    }
}

impl MetadataWorkQueue {
    pub(crate) fn new(capture_ids: bool) -> Self {
        Self {
            hierarchy_items: Vec::new(),
            hierarchy_indices: std::collections::HashMap::new(),
            media_items: Vec::with_capacity(MAX_IN_MEMORY_METADATA_ITEMS),
            media_indices: std::collections::HashMap::new(),
            spool: None,
            spooled_items: 0,
            captured_ids: capture_ids.then(Vec::new),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.hierarchy_items.is_empty() && self.media_items.is_empty() && self.spooled_items == 0
    }

    pub(crate) async fn push(&mut self, item: QueuedMetadataItem) -> anyhow::Result<()> {
        if is_tv_hierarchy_metadata_item(&item) {
            if let Some(&index) = self.hierarchy_indices.get(&item.id) {
                merge_queued_metadata_item(&mut self.hierarchy_items[index], item);
                return Ok(());
            }
            self.hierarchy_indices
                .insert(item.id, self.hierarchy_items.len());
            if let Some(ids) = self.captured_ids.as_mut() {
                ids.push(item.id);
            }
            self.hierarchy_items.push(item);
            return Ok(());
        }
        if let Some(&index) = self.media_indices.get(&item.id) {
            merge_queued_metadata_item(&mut self.media_items[index], item);
            return Ok(());
        }
        // A full batch may still absorb duplicates. Spill only when the next
        // distinct media item would exceed the in-memory limit.
        if self.media_items.len() >= MAX_IN_MEMORY_METADATA_ITEMS {
            self.spill_media_items().await?;
        }
        self.media_indices.insert(item.id, self.media_items.len());
        if let Some(ids) = self.captured_ids.as_mut() {
            ids.push(item.id);
        }
        self.media_items.push(item);
        Ok(())
    }

    async fn spill_media_items(&mut self) -> anyhow::Result<()> {
        let spool = match &mut self.spool {
            Some(file) => file,
            None => {
                // runtime-guard: allow-blocking(spawn_blocking-metadata-spool)
                let file = tokio::task::spawn_blocking(tempfile::tempfile).await??;
                self.spool.insert(tokio::fs::File::from_std(file))
            }
        };
        let mut buffer = Vec::with_capacity(self.media_items.len().saturating_mul(256));
        for item in &self.media_items {
            serde_json::to_writer(&mut buffer, item)?;
            buffer.push(b'\n');
        }
        spool.write_all(&buffer).await?;
        self.spooled_items += self.media_items.len();
        self.media_items.clear();
        self.media_indices.clear();
        Ok(())
    }

    pub(crate) async fn finish(mut self) -> anyhow::Result<MetadataWork> {
        if let Some(spool) = &mut self.spool {
            spool.flush().await?;
            spool.rewind().await?;
        }
        Ok(MetadataWork {
            hierarchy_items: self.hierarchy_items,
            media_items: self.media_items,
            spool: self.spool,
            captured_ids: self.captured_ids,
        })
    }
}

pub(crate) fn merge_queued_metadata_item(
    existing: &mut QueuedMetadataItem,
    incoming: QueuedMetadataItem,
) {
    existing.force_title_search |= incoming.force_title_search;
    if existing.media_path.is_none() {
        existing.media_path = incoming.media_path;
    }
    if existing.nfo_path.is_none() {
        existing.nfo_path = incoming.nfo_path;
    }
    if existing.image_paths.is_empty() {
        existing.image_paths = incoming.image_paths;
    } else if !incoming.image_paths.is_empty() {
        for path in incoming.image_paths {
            if !existing.image_paths.contains(&path) {
                existing.image_paths.push(path);
            }
        }
    }
    if existing.mediainfo_sidecar_path.is_none() {
        existing.mediainfo_sidecar_path = incoming.mediainfo_sidecar_path;
    }
    existing.sibling_sidecar_checked |= incoming.sibling_sidecar_checked;
    existing.probe = existing.probe.max(incoming.probe);
    existing.is_new |= incoming.is_new;
    existing.metadata = existing.metadata.max(incoming.metadata);
    for path in incoming.replace_local_image_paths {
        if !existing.replace_local_image_paths.contains(&path) {
            existing.replace_local_image_paths.push(path);
        }
    }
}

pub(crate) fn is_tv_hierarchy_metadata_item(item: &QueuedMetadataItem) -> bool {
    matches!(item.item_type.as_str(), "Series" | "Season")
}

pub(crate) fn season_display_name(season_number: Option<i32>) -> String {
    season_number
        .map(|n| format!("Season {n}"))
        .unwrap_or_else(|| "Season Unknown".into())
}

pub(crate) fn tv_display_names(series_name: &str, season_name: &str) -> serde_json::Value {
    serde_json::json!({
        "SeriesName": series_name,
        "SeasonName": season_name,
    })
}

fn media_type_for_item_type(item_type: &str) -> emby_metadata::provider::MediaType {
    match item_type {
        "Series" => emby_metadata::provider::MediaType::Series,
        "Season" => emby_metadata::provider::MediaType::Season,
        "Episode" => emby_metadata::provider::MediaType::Episode,
        _ => emby_metadata::provider::MediaType::Movie,
    }
}

/// Returns `true` if any local sidecar image maps to a known artwork slot
/// (`Primary`, `Backdrop`, `Logo`, `Thumb`, `Banner`, `Disc`, `Art`) that is
/// currently empty in the database. Existing slots are never overwritten here.
pub(crate) fn has_empty_local_artwork_slot(
    item_type: &str,
    media_path: Option<&Path>,
    image_tags: &serde_json::Value,
    backdrop_image_tags: &serde_json::Value,
    local_image_paths: &[PathBuf],
) -> bool {
    if local_image_paths.is_empty() {
        return false;
    }
    let media_type = media_type_for_item_type(item_type);
    let has_backdrop = backdrop_image_tags
        .as_array()
        .is_some_and(|arr| !arr.is_empty());
    local_image_paths.iter().any(|path| {
        let Some(slot) = emby_metadata::scraper::local_image_type(media_type, media_path, path)
        else {
            return false;
        };
        if slot == "Backdrop" {
            !has_backdrop
        } else {
            image_tags
                .get(slot)
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
        }
    })
}

#[cfg(test)]
pub(crate) fn item_needs_image_scrape(
    item_type: &str,
    image_tags: &serde_json::Value,
    lib_opts: &serde_json::Value,
    local_image_paths: &[PathBuf],
) -> bool {
    item_needs_image_scrape_with_backdrops(
        item_type,
        None,
        image_tags,
        &serde_json::Value::Null,
        lib_opts,
        local_image_paths,
    )
}

pub(crate) fn item_needs_image_scrape_with_backdrops(
    item_type: &str,
    media_path: Option<&Path>,
    image_tags: &serde_json::Value,
    backdrop_image_tags: &serde_json::Value,
    lib_opts: &serde_json::Value,
    local_image_paths: &[PathBuf],
) -> bool {
    let has_primary = image_tags
        .get("Primary")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|tag| !tag.is_empty());
    if has_primary {
        return has_empty_local_artwork_slot(
            item_type,
            media_path,
            image_tags,
            backdrop_image_tags,
            local_image_paths,
        );
    }
    if !local_image_paths.is_empty() {
        return true;
    }

    if emby_metadata::scraper::matching_type_options(lib_opts, item_type).is_none() {
        return false;
    }
    // Delegate directly to `ScrapeOptions` so partial `ImageOptions` overrides
    // (e.g. customizing only Backdrop limits) follow the exact same rule as
    // `scrape_item_full`: unlisted image types retain their Emby defaults, and
    // only an explicit `Primary` entry with `Limit: 0` disables poster scraping.
    let scrape_opts =
        emby_metadata::scraper::ScrapeOptions::from_library_options(lib_opts, item_type);
    if scrape_opts.image_limit("Primary") == 0 {
        return false;
    }
    !scrape_opts.image_fetchers_configured || !scrape_opts.image_fetcher_order.is_empty()
}

pub(crate) fn item_needs_tvdb_crosswalk(
    item_type: &str,
    provider_ids: &serde_json::Value,
    lib_opts: &serde_json::Value,
    tvdb_available: bool,
) -> bool {
    if !tvdb_available || !item_type.eq_ignore_ascii_case("Movie") {
        return false;
    }
    let Some(provider_ids) = provider_ids.as_object() else {
        return false;
    };
    if provider_ids
        .get("Tvdb")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.trim().is_empty())
    {
        return false;
    }
    let has_stable_identity = ["Tmdb", "Imdb"].iter().any(|provider| {
        provider_ids
            .get(*provider)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.trim().is_empty())
    });
    if !has_stable_identity {
        return false;
    }

    let Some(type_options) = emby_metadata::scraper::matching_type_options(lib_opts, item_type)
    else {
        return true;
    };
    let (fetchers, configured) = emby_metadata::scraper::configured_fetcher_order(
        type_options,
        "MetadataFetcherOrder",
        "MetadataFetchers",
    );
    !configured
        || fetchers
            .iter()
            .any(|fetcher| fetcher.eq_ignore_ascii_case("TheTvDb"))
}

pub(crate) const SERIES_SEARCH_IDENTITY_VERSION: i64 = 1;

async fn local_series_provider_ids(
    folder_path: Option<&Path>,
    series_nfo_path: Option<&Path>,
    read_local_metadata: bool,
) -> Result<Vec<(String, String)>, ScanReadError> {
    let mut raw = std::collections::HashMap::new();
    if read_local_metadata
        && let Some(path) = series_nfo_path
        && probe_path_exists(path)
            .await
            .map_err(|e| ScanReadError::new(path, e))?
    {
        match emby_scanner::nfo::parse_file(path).await {
            Ok(nfo) => {
                for (provider, value) in nfo.provider_ids {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        raw.insert(provider, trimmed.to_string());
                    }
                }
            }
            Err(emby_core::error::AppError::IoError(error)) => {
                return Err(ScanReadError::new(path, error));
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "Failed to parse series NFO");
            }
        }
    }
    let nfo_has_trusted_id = ["Tmdb", "Tvdb", "Imdb", "Bangumi"].iter().any(|provider| {
        raw.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(provider) && !v.trim().is_empty())
    });
    if !nfo_has_trusted_id && let Some(dir) = folder_path {
        for (provider, value) in
            emby_scanner::provider_ids::extract_provider_ids_from_path(dir, "Series")
        {
            raw.entry(provider).or_insert(value);
        }
    }
    let mut ordered = Vec::new();
    for (key, norm) in [
        ("Tmdb", "tmdb"),
        ("Tvdb", "tvdb"),
        ("Imdb", "imdb"),
        ("Bangumi", "bangumi"),
    ] {
        if let Some(val) = raw
            .iter()
            .find_map(|(k, v)| k.eq_ignore_ascii_case(key).then_some(v))
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                ordered.push((norm.to_string(), trimmed.to_ascii_lowercase()));
            }
        }
    }
    Ok(ordered)
}

fn path_provider_ids_conflict(
    existing_path: Option<&str>,
    incoming_local_ids: &[(String, String)],
) -> bool {
    let Some(path_str) = existing_path.map(str::trim).filter(|p| !p.is_empty()) else {
        return false;
    };
    if incoming_local_ids.is_empty() {
        return false;
    }
    let existing_ids =
        emby_scanner::provider_ids::extract_provider_ids_from_path(Path::new(path_str), "Series");
    for (provider, incoming_val) in incoming_local_ids {
        if let Some(existing_val) = existing_ids
            .iter()
            .find_map(|(k, v)| k.eq_ignore_ascii_case(provider).then_some(v.trim()))
            && !existing_val.is_empty()
            && !existing_val.eq_ignore_ascii_case(incoming_val)
        {
            return true;
        }
    }
    false
}

/// Only an explicit negative existence check confirms a vanished path.
async fn path_confirmed_missing(path: &str) -> Result<bool, ScanReadError> {
    let path = Path::new(path);
    probe_path_exists(path)
        .await
        .map(|exists| !exists)
        .map_err(|error| ScanReadError::new(path, error))
}

/// Only update a synthetic container's stored folder path when its previous
/// path was unset or explicitly confirmed gone on disk (online/offline rename).
/// When two folders for the same show coexist simultaneously (or mount IO is
/// transiently unavailable), keep the established primary path stable.
async fn should_update_hierarchy_path(
    existing_path: Option<&str>,
    new_path: &str,
) -> Result<bool, ScanReadError> {
    let Some(old_path) = existing_path.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(true);
    };
    if old_path == new_path {
        return Ok(false);
    }
    path_confirmed_missing(old_path).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_series_item(
    pool: &emby_db::PgPool,
    library_id: i64,
    name: &str,
    search_name: &str,
    year: Option<i32>,
    folder_path: Option<&Path>,
    series_nfo_path: Option<&Path>,
    read_local_metadata: bool,
) -> anyhow::Result<HierarchyItem> {
    let folder_path_str = folder_path.map(|path| path.to_string_lossy().into_owned());
    // Resolution priority:
    // 1. Exact folder path match (preserves identity after online directory renames)
    // 2. Local provider ID match from `tvshow.nfo` (when enabled) or folder `[tmdbid-...]`
    // 3. Name / OriginalTitle / ParsedName + compatible year match (excluding conflicting IDs)
    let mut existing = if let Some(path_str) = folder_path_str.as_deref() {
        emby_db::repo::items::find_synthetic_series_by_path(pool, library_id, path_str).await?
    } else {
        None
    };
    let local_ids = if existing.is_none() {
        local_series_provider_ids(folder_path, series_nfo_path, read_local_metadata).await?
    } else {
        Vec::new()
    };
    if existing.is_none() && !local_ids.is_empty() {
        existing = emby_db::repo::items::find_synthetic_series_by_provider_ids(
            pool, library_id, &local_ids,
        )
        .await?;
    }
    if existing.is_none() {
        let candidate = emby_db::repo::items::find_synthetic_series_by_name_and_year(
            pool, library_id, name, year, &local_ids,
        )
        .await?;
        if let Some(row) = candidate {
            let folder_tag_conflict = path_provider_ids_conflict(row.path.as_deref(), &local_ids);
            // Do not collapse a newly discovered explicitly ID-tagged folder onto
            // a DIFFERENT still-existing (or IO-uncertain) unscraped folder of the same name.
            let distinct_coexisting_unscraped = !local_ids.is_empty()
                && row.provider_ids == serde_json::json!({})
                && match (row.path.as_deref(), folder_path_str.as_deref()) {
                    (Some(old_path), Some(new_path)) if old_path != new_path => {
                        !path_confirmed_missing(old_path).await?
                    }
                    _ => false,
                };
            if !folder_tag_conflict && !distinct_coexisting_unscraped {
                existing = Some(row);
            }
        }
    }

    if let Some(row) = existing {
        if let Some(path_str) = folder_path_str.as_deref()
            && should_update_hierarchy_path(row.path.as_deref(), path_str).await?
        {
            emby_db::repo::items::update_version_path(pool, row.id, path_str).await?;
        }
        let has_provider_ids = row.provider_ids != serde_json::json!({});
        if has_provider_ids {
            return Ok(HierarchyItem {
                id: row.id,
                needs_scrape: false,
                force_title_search: false,
                display_name: Some(row.name),
                image_tags: row.image_tags,
                backdrop_image_tags: row.backdrop_image_tags,
                has_provider_ids: true,
            });
        }
        let search_name_changed = row
            .extra_data
            .get("ParsedSearchName")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|previous| !previous.eq_ignore_ascii_case(search_name));
        let search_changed = search_name_changed
            || row
                .extra_data
                .get("ParsedSearchVersion")
                .and_then(serde_json::Value::as_i64)
                != Some(SERIES_SEARCH_IDENTITY_VERSION);
        let mut merged_extra = row.extra_data.clone();
        let before = merged_extra.clone();
        if !merged_extra.is_object() {
            merged_extra = serde_json::json!({});
        }
        if let Some(obj) = merged_extra.as_object_mut() {
            obj.insert("ParsedName".into(), serde_json::json!(name));
            obj.insert("ParsedSearchName".into(), serde_json::json!(search_name));
            obj.insert(
                "ParsedSearchVersion".into(),
                serde_json::json!(SERIES_SEARCH_IDENTITY_VERSION),
            );
            if let Some(year) = year {
                obj.insert("ParsedYear".into(), serde_json::json!(year));
            }
        }
        if merged_extra != before {
            let update = emby_db::repo::items::MediaItemUpdate {
                extra_data: Some(merged_extra),
                ..Default::default()
            };
            emby_db::repo::items::update_metadata(pool, row.id, &update).await?;
        }
        return Ok(HierarchyItem {
            id: row.id,
            needs_scrape: true,
            force_title_search: search_changed,
            display_name: Some(row.name),
            image_tags: row.image_tags,
            backdrop_image_tags: row.backdrop_image_tags,
            has_provider_ids: false,
        });
    }

    let mut parsed_identity = serde_json::json!({
        "ParsedName": name,
        "ParsedSearchName": search_name,
        "ParsedSearchVersion": SERIES_SEARCH_IDENTITY_VERSION,
    });
    if let (Some(object), Some(year)) = (parsed_identity.as_object_mut(), year) {
        object.insert("ParsedYear".into(), serde_json::json!(year));
    }
    let row = MediaItemInsert {
        name: name.to_string(),
        sort_name: Some(name.to_lowercase()),
        item_type: "Series".into(),
        library_id,
        path: folder_path_str,
        production_year: year,
        date_created: chrono::Utc::now(),
        is_folder: true,
        is_synthetic: true,
        extra_data: parsed_identity,
        ..MediaItemInsert::empty_json_defaults()
    };
    let id = emby_db::repo::items::insert(pool, &row).await?;
    Ok(HierarchyItem {
        id,
        needs_scrape: true,
        force_title_search: false,
        display_name: Some(name.to_string()),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        has_provider_ids: false,
    })
}

pub(crate) async fn ensure_season_item(
    pool: &emby_db::PgPool,
    library_id: i64,
    series_id: i64,
    series_name: &str,
    season_number: Option<i32>,
    folder_path: Option<&Path>,
) -> anyhow::Result<HierarchyItem> {
    let folder_path_str = folder_path.map(|path| path.to_string_lossy().into_owned());
    let name = season_display_name(season_number);

    if let Some(row) = emby_db::repo::items::find_synthetic_season_by_number(
        pool,
        library_id,
        series_id,
        season_number,
    )
    .await?
    {
        if let Some(path_str) = folder_path_str.as_deref()
            && should_update_hierarchy_path(row.path.as_deref(), path_str).await?
        {
            emby_db::repo::items::update_version_path(pool, row.id, path_str).await?;
        }
        let has_provider_ids = row.provider_ids != serde_json::json!({});
        let display_name = if has_provider_ids { row.name } else { name };
        let needs_extra_update = row.extra_data.get("SeriesName").and_then(|v| v.as_str())
            != Some(series_name)
            || row.extra_data.get("SeasonName").and_then(|v| v.as_str())
                != Some(display_name.as_str());
        if needs_extra_update {
            let update = emby_db::repo::items::MediaItemUpdate {
                extra_data: Some(tv_display_names(series_name, &display_name)),
                ..Default::default()
            };
            emby_db::repo::items::update_metadata(pool, row.id, &update).await?;
        }
        return Ok(HierarchyItem {
            id: row.id,
            needs_scrape: !has_provider_ids,
            force_title_search: false,
            display_name: Some(display_name),
            image_tags: row.image_tags,
            backdrop_image_tags: row.backdrop_image_tags,
            has_provider_ids,
        });
    }

    let row = MediaItemInsert {
        name: name.clone(),
        sort_name: Some(format!(
            "{:04}-{}",
            season_number.unwrap_or(-1),
            name.to_lowercase()
        )),
        item_type: "Season".into(),
        library_id,
        parent_id: Some(series_id),
        series_id: Some(series_id),
        index_number: season_number,
        path: folder_path_str,
        date_created: chrono::Utc::now(),
        is_folder: true,
        is_synthetic: true,
        extra_data: tv_display_names(series_name, &name),
        ..MediaItemInsert::empty_json_defaults()
    };
    let id = emby_db::repo::items::insert(pool, &row).await?;
    Ok(HierarchyItem {
        id,
        needs_scrape: true,
        force_title_search: false,
        display_name: Some(name),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        has_provider_ids: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_series_provider_ids_extracts_bangumi_from_nfo_and_folder() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let tagged_folder = dir.path().join("Frieren (2023) [bangumiid=400602]");
        tokio::fs::create_dir_all(&tagged_folder).await?;

        let from_folder = local_series_provider_ids(Some(&tagged_folder), None, true).await?;
        assert_eq!(from_folder, vec![("bangumi".into(), "400602".into())]);

        let nfo_path = tagged_folder.join("tvshow.nfo");
        tokio::fs::write(
            &nfo_path,
            "<tvshow><tmdbid>209867</tmdbid><bangumiid>400602</bangumiid></tvshow>",
        )
        .await?;
        let from_nfo =
            local_series_provider_ids(Some(&tagged_folder), Some(&nfo_path), true).await?;
        assert_eq!(
            from_nfo,
            vec![
                ("tmdb".into(), "209867".into()),
                ("bangumi".into(), "400602".into()),
            ]
        );

        let bangumi_only_nfo = dir.path().join("bangumi_only.nfo");
        tokio::fs::write(
            &bangumi_only_nfo,
            "<tvshow><bangumiid>400602</bangumiid></tvshow>",
        )
        .await?;
        let other_folder = dir.path().join("Frieren [tmdbid=999999]");
        tokio::fs::create_dir_all(&other_folder).await?;
        let nfo_anchors_identity =
            local_series_provider_ids(Some(&other_folder), Some(&bangumi_only_nfo), true).await?;
        assert_eq!(
            nfo_anchors_identity,
            vec![("bangumi".into(), "400602".into())]
        );
        Ok(())
    }
}
