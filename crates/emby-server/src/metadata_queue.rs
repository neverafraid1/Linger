//! Post-scan metadata work queue and TV series/season hierarchy resolution.

use std::path::{Path, PathBuf};

use tokio::io::{AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone)]
pub(crate) struct HierarchyItem {
    pub(crate) id: uuid::Uuid,
    pub(crate) needs_scrape: bool,
    pub(crate) force_title_search: bool,
    pub(crate) display_name: Option<String>,
    pub(crate) image_tags: serde_json::Value,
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
                && item_needs_image_scrape(item_type, &self.image_tags, lib_opts, local_images))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct QueuedMetadataItem {
    pub(crate) id: uuid::Uuid,
    pub(crate) name: String,
    pub(crate) year: Option<i32>,
    pub(crate) item_type: String,
    pub(crate) media_path: Option<PathBuf>,
    pub(crate) media_read_path: Option<PathBuf>,
    pub(crate) nfo_path: Option<PathBuf>,
    pub(crate) image_paths: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) mediainfo_sidecar_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) sibling_sidecar_checked: bool,
    #[serde(default)]
    pub(crate) force_live_probe: bool,
    #[serde(default)]
    pub(crate) force_title_search: bool,
    #[serde(default)]
    pub(crate) is_new: bool,
}

pub(crate) const MAX_IN_MEMORY_METADATA_ITEMS: usize = 2_048;

/// First scans can enqueue hundreds of thousands of rich metadata work items.
/// Keep hierarchy work in memory for ordering, but spill media-bearing work to
/// an anonymous temporary file once the bounded hot batch is full.
pub(crate) struct MetadataWorkQueue {
    pub(crate) hierarchy_items: Vec<QueuedMetadataItem>,
    pub(crate) hierarchy_indices: std::collections::HashMap<uuid::Uuid, usize>,
    pub(crate) media_items: Vec<QueuedMetadataItem>,
    pub(crate) media_indices: std::collections::HashMap<uuid::Uuid, usize>,
    pub(crate) spool: tokio::fs::File,
    pub(crate) spooled_items: usize,
    pub(crate) captured_ids: Option<Vec<uuid::Uuid>>,
}

pub(crate) struct MetadataWork {
    pub(crate) hierarchy_items: Vec<QueuedMetadataItem>,
    pub(crate) media_items: Vec<QueuedMetadataItem>,
    pub(crate) spool: Option<tokio::fs::File>,
    pub(crate) captured_ids: Option<Vec<uuid::Uuid>>,
}

impl MetadataWorkQueue {
    pub(crate) fn new(capture_ids: bool) -> std::io::Result<Self> {
        Ok(Self {
            hierarchy_items: Vec::new(),
            hierarchy_indices: std::collections::HashMap::new(),
            media_items: Vec::with_capacity(MAX_IN_MEMORY_METADATA_ITEMS),
            media_indices: std::collections::HashMap::new(),
            spool: tokio::fs::File::from_std(tempfile::tempfile()?),
            spooled_items: 0,
            captured_ids: capture_ids.then(Vec::new),
        })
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
        self.media_indices.insert(item.id, self.media_items.len());
        if let Some(ids) = self.captured_ids.as_mut() {
            ids.push(item.id);
        }
        self.media_items.push(item);
        if self.media_items.len() >= MAX_IN_MEMORY_METADATA_ITEMS {
            self.spill_media_items().await?;
        }
        Ok(())
    }

    async fn spill_media_items(&mut self) -> anyhow::Result<()> {
        let mut buffer = Vec::with_capacity(self.media_items.len().saturating_mul(256));
        for item in self.media_items.drain(..) {
            serde_json::to_writer(&mut buffer, &item)?;
            buffer.push(b'\n');
            self.spooled_items += 1;
        }
        if !buffer.is_empty() {
            self.spool.write_all(&buffer).await?;
        }
        self.media_indices.clear();
        Ok(())
    }

    pub(crate) async fn finish(mut self) -> anyhow::Result<MetadataWork> {
        let spool = if self.spooled_items == 0 {
            None
        } else {
            self.spool.flush().await?;
            self.spool.rewind().await?;
            Some(self.spool)
        };
        Ok(MetadataWork {
            hierarchy_items: self.hierarchy_items,
            media_items: self.media_items,
            spool,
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
    if existing.media_read_path.is_none() {
        existing.media_read_path = incoming.media_read_path;
    }
    if existing.nfo_path.is_none() {
        existing.nfo_path = incoming.nfo_path;
    }
    if existing.image_paths.is_empty() {
        existing.image_paths = incoming.image_paths;
    }
    if existing.mediainfo_sidecar_path.is_none() {
        existing.mediainfo_sidecar_path = incoming.mediainfo_sidecar_path;
    }
    existing.sibling_sidecar_checked |= incoming.sibling_sidecar_checked;
    existing.force_live_probe |= incoming.force_live_probe;
    existing.is_new |= incoming.is_new;
}

pub(crate) fn is_tv_hierarchy_metadata_item(item: &QueuedMetadataItem) -> bool {
    matches!(item.item_type.as_str(), "Series" | "Season")
}

#[cfg(test)]
pub(crate) async fn queue_metadata_item(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    year: Option<i32>,
    item_type: impl Into<String>,
) -> anyhow::Result<()> {
    queue_metadata_item_with_local(
        queue,
        id,
        name,
        year,
        item_type,
        None,
        None,
        None,
        Vec::new(),
        None,
        false,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_series_metadata_item(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    year: Option<i32>,
    force_title_search: bool,
    folder_path: Option<PathBuf>,
    nfo_path: Option<PathBuf>,
    image_paths: Vec<PathBuf>,
) -> anyhow::Result<()> {
    queue
        .push(QueuedMetadataItem {
            id,
            name: name.into(),
            year,
            item_type: "Series".into(),
            media_path: folder_path,
            media_read_path: None,
            nfo_path,
            image_paths,
            mediainfo_sidecar_path: None,
            sibling_sidecar_checked: false,
            force_live_probe: false,
            force_title_search,
            is_new: false,
        })
        .await
}

pub(crate) async fn queue_season_metadata_item(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    folder_path: Option<PathBuf>,
    nfo_path: Option<PathBuf>,
    image_paths: Vec<PathBuf>,
) -> anyhow::Result<()> {
    queue
        .push(QueuedMetadataItem {
            id,
            name: name.into(),
            year: None,
            item_type: "Season".into(),
            media_path: folder_path,
            media_read_path: None,
            nfo_path,
            image_paths,
            mediainfo_sidecar_path: None,
            sibling_sidecar_checked: false,
            force_live_probe: false,
            force_title_search: false,
            is_new: false,
        })
        .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_metadata_item_with_local(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    year: Option<i32>,
    item_type: impl Into<String>,
    media_path: Option<PathBuf>,
    media_read_path: Option<PathBuf>,
    nfo_path: Option<PathBuf>,
    image_paths: Vec<PathBuf>,
    mediainfo_sidecar_path: Option<PathBuf>,
    sibling_sidecar_checked: bool,
    force_live_probe: bool,
) -> anyhow::Result<()> {
    queue_metadata_item_with_local_flag(
        queue,
        id,
        name,
        year,
        item_type,
        media_path,
        media_read_path,
        nfo_path,
        image_paths,
        mediainfo_sidecar_path,
        sibling_sidecar_checked,
        force_live_probe,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_metadata_item_with_local_flag(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    year: Option<i32>,
    item_type: impl Into<String>,
    media_path: Option<PathBuf>,
    media_read_path: Option<PathBuf>,
    nfo_path: Option<PathBuf>,
    image_paths: Vec<PathBuf>,
    mediainfo_sidecar_path: Option<PathBuf>,
    sibling_sidecar_checked: bool,
    force_live_probe: bool,
    is_new: bool,
) -> anyhow::Result<()> {
    queue
        .push(QueuedMetadataItem {
            id,
            name: name.into(),
            year,
            item_type: item_type.into(),
            media_path,
            media_read_path,
            nfo_path,
            image_paths,
            mediainfo_sidecar_path,
            sibling_sidecar_checked,
            force_live_probe,
            force_title_search: false,
            is_new,
        })
        .await
}

pub(crate) fn season_display_name(season_number: Option<i32>) -> String {
    season_number
        .map(|n| format!("Season {n}"))
        .unwrap_or_else(|| "Season Unknown".into())
}

pub(crate) fn scrape_options_for_item(
    lib_opts: &serde_json::Value,
    item_type: &str,
) -> emby_metadata::scraper::ScrapeOptions {
    emby_metadata::scraper::ScrapeOptions::from_library_options(lib_opts, item_type)
}

pub(crate) fn item_needs_image_scrape(
    item_type: &str,
    image_tags: &serde_json::Value,
    lib_opts: &serde_json::Value,
    local_image_paths: &[PathBuf],
) -> bool {
    let has_primary = image_tags
        .get("Primary")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|tag| !tag.is_empty());
    if has_primary {
        return false;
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
    let scrape_opts = scrape_options_for_item(lib_opts, item_type);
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
) -> Vec<(String, String)> {
    let mut raw = std::collections::HashMap::new();
    if read_local_metadata && let Some(nfo_path) = series_nfo_path {
        let exists = match tokio::fs::try_exists(nfo_path).await {
            Ok(exists) => exists,
            Err(error) => {
                tracing::warn!(
                    path = %nfo_path.display(),
                    %error,
                    "Failed to check whether series NFO exists"
                );
                false
            }
        };
        if exists {
            match emby_scanner::nfo::parse_file(nfo_path).await {
                Ok(nfo) => {
                    for (provider, value) in nfo.provider_ids {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() {
                            raw.insert(provider, trimmed.to_string());
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        path = %nfo_path.display(),
                        %error,
                        "Failed to parse series NFO during hierarchy resolution"
                    );
                }
            }
        }
    }
    let nfo_has_trusted_id = ["Tmdb", "Tvdb", "Imdb"].iter().any(|provider| {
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
    for (key, norm) in [("Tmdb", "tmdb"), ("Tvdb", "tvdb"), ("Imdb", "imdb")] {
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
    ordered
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

/// Return `true` ONLY when the OS explicitly confirms `path` does not exist
/// (`Ok(false)`). Transient NAS / mount IO or permission errors log a warning
/// and conservatively return `false` so existing hierarchy paths and coexisting
/// folders are never misclassified as vanished.
async fn path_confirmed_missing(path: &str) -> bool {
    match tokio::fs::try_exists(path).await {
        Ok(exists) => !exists,
        Err(error) => {
            tracing::warn!(
                path = %path,
                %error,
                "Failed to check whether existing hierarchy path still exists; preserving current mapping"
            );
            false
        }
    }
}

/// Only update a synthetic container's stored folder path when its previous
/// path was unset or explicitly confirmed gone on disk (online/offline rename).
/// When two folders for the same show coexist simultaneously (or mount IO is
/// transiently unavailable), keep the established primary path stable.
async fn should_update_hierarchy_path(existing_path: Option<&str>, new_path: &str) -> bool {
    let Some(old_path) = existing_path.map(str::trim).filter(|p| !p.is_empty()) else {
        return true;
    };
    if old_path == new_path {
        return false;
    }
    path_confirmed_missing(old_path).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_series_item(
    pool: &emby_db::PgPool,
    library_id: uuid::Uuid,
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
        local_series_provider_ids(folder_path, series_nfo_path, read_local_metadata).await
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
                        !path_confirmed_missing(old_path).await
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
            && should_update_hierarchy_path(row.path.as_deref(), path_str).await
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
    let row = emby_db::repo::items::MediaItemInsert {
        name: name.to_string(),
        sort_name: Some(name.to_lowercase()),
        item_type: "Series".into(),
        library_id,
        path: folder_path_str,
        production_year: year,
        date_created: chrono::Utc::now(),
        is_folder: true,
        is_synthetic: true,
        media_sources: serde_json::json!([]),
        media_streams: serde_json::json!([]),
        provider_ids: serde_json::json!({}),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        people: serde_json::json!([]),
        genres: serde_json::json!([]),
        studios: serde_json::json!([]),
        tags: serde_json::json!([]),
        chapters: serde_json::json!([]),
        external_urls: serde_json::json!([]),
        remote_trailers: serde_json::json!([]),
        locked_fields: serde_json::json!([]),
        extra_data: parsed_identity,
        ..Default::default()
    };
    let id = emby_db::repo::items::insert(pool, &row).await?;
    Ok(HierarchyItem {
        id,
        needs_scrape: true,
        force_title_search: false,
        display_name: Some(name.to_string()),
        image_tags: serde_json::json!({}),
        has_provider_ids: false,
    })
}

pub(crate) async fn ensure_season_item(
    pool: &emby_db::PgPool,
    library_id: uuid::Uuid,
    series_id: uuid::Uuid,
    series_name: &str,
    season_number: Option<i32>,
    folder_path: Option<&Path>,
) -> anyhow::Result<HierarchyItem> {
    let folder_path_str = folder_path.map(|path| path.to_string_lossy().into_owned());
    let season_name = season_number
        .map(|n| format!("Season {n}"))
        .unwrap_or_else(|| "Season Unknown".into());
    let season_extra = serde_json::json!({
        "SeriesName": series_name,
        "SeasonName": season_name,
    });

    if let Some(row) = emby_db::repo::items::find_synthetic_season_by_number(
        pool,
        library_id,
        series_id,
        season_number,
    )
    .await?
    {
        if let Some(path_str) = folder_path_str.as_deref()
            && should_update_hierarchy_path(row.path.as_deref(), path_str).await
        {
            emby_db::repo::items::update_version_path(pool, row.id, path_str).await?;
        }
        let display_name = if row.provider_ids == serde_json::json!({}) {
            season_name.clone()
        } else {
            row.name.clone()
        };
        let needs_extra_update = row.extra_data.get("SeriesName").and_then(|v| v.as_str())
            != Some(series_name)
            || row.extra_data.get("SeasonName").and_then(|v| v.as_str())
                != Some(display_name.as_str());
        if needs_extra_update {
            let update = emby_db::repo::items::MediaItemUpdate {
                extra_data: Some(serde_json::json!({
                    "SeriesName": series_name,
                    "SeasonName": display_name,
                })),
                ..Default::default()
            };
            emby_db::repo::items::update_metadata(pool, row.id, &update).await?;
        }
        let has_provider_ids = row.provider_ids != serde_json::json!({});
        return Ok(HierarchyItem {
            id: row.id,
            needs_scrape: !has_provider_ids,
            force_title_search: false,
            display_name: Some(display_name),
            image_tags: row.image_tags,
            has_provider_ids,
        });
    }

    let name = season_name;
    let row = emby_db::repo::items::MediaItemInsert {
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
        media_sources: serde_json::json!([]),
        media_streams: serde_json::json!([]),
        provider_ids: serde_json::json!({}),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        people: serde_json::json!([]),
        genres: serde_json::json!([]),
        studios: serde_json::json!([]),
        tags: serde_json::json!([]),
        chapters: serde_json::json!([]),
        external_urls: serde_json::json!([]),
        remote_trailers: serde_json::json!([]),
        locked_fields: serde_json::json!([]),
        extra_data: season_extra,
        ..Default::default()
    };
    let id = emby_db::repo::items::insert(pool, &row).await?;
    Ok(HierarchyItem {
        id,
        needs_scrape: true,
        force_title_search: false,
        display_name: Some(name),
        image_tags: serde_json::json!({}),
        has_provider_ids: false,
    })
}
