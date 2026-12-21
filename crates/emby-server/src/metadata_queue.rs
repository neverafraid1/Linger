//! Post-scan metadata work queue and TV series/season hierarchy resolution.

use std::path::PathBuf;

use tokio::io::{AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone)]
pub(crate) struct HierarchyItem {
    pub(crate) id: uuid::Uuid,
    pub(crate) needs_scrape: bool,
    pub(crate) force_title_search: bool,
    pub(crate) display_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SeriesImageContext {
    pub(crate) primary_tag: Option<String>,
    pub(crate) logo_tag: Option<String>,
    pub(crate) thumb_tag: Option<String>,
    pub(crate) backdrop_tags: Vec<String>,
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
    pub(crate) force_title_search: bool,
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
        for item in self.media_items.drain(..) {
            let mut bytes = serde_json::to_vec(&item)?;
            bytes.push(b'\n');
            self.spool.write_all(&bytes).await?;
            self.spooled_items += 1;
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
}

pub(crate) fn is_tv_hierarchy_metadata_item(item: &QueuedMetadataItem) -> bool {
    matches!(item.item_type.as_str(), "Series" | "Season")
}

pub(crate) fn series_image_context_from_row(
    row: &emby_db::models::MediaItemRow,
) -> SeriesImageContext {
    let image_tags: std::collections::HashMap<String, String> =
        serde_json::from_value(row.image_tags.clone()).unwrap_or_default();
    let backdrop_tags: Vec<String> =
        serde_json::from_value(row.backdrop_image_tags.clone()).unwrap_or_default();
    let primary_tag = image_tags.get("Primary").cloned();
    SeriesImageContext {
        primary_tag: primary_tag.clone(),
        logo_tag: image_tags
            .get("Logo")
            .cloned()
            .or_else(|| primary_tag.clone()),
        thumb_tag: image_tags
            .get("Thumb")
            .cloned()
            .or_else(|| primary_tag.clone()),
        backdrop_tags,
    }
}

pub(crate) async fn series_image_context(
    pool: &emby_db::PgPool,
    series_id: uuid::Uuid,
) -> anyhow::Result<SeriesImageContext> {
    Ok(emby_db::repo::items::get_by_id(pool, series_id)
        .await?
        .as_ref()
        .map(series_image_context_from_row)
        .unwrap_or_default())
}

pub(crate) fn apply_series_image_context(
    extra_data: &mut serde_json::Value,
    series_id: uuid::Uuid,
    context: &SeriesImageContext,
) {
    if !extra_data.is_object() {
        *extra_data = serde_json::json!({});
    }
    if let Some(obj) = extra_data.as_object_mut() {
        if let Some(primary_tag) = context.primary_tag.as_deref() {
            obj.insert(
                "SeriesPrimaryImageItemId".into(),
                serde_json::json!(series_id.to_string()),
            );
            obj.insert(
                "SeriesPrimaryImageTag".into(),
                serde_json::json!(primary_tag),
            );
            obj.insert(
                "ParentPrimaryImageItemId".into(),
                serde_json::json!(series_id.to_string()),
            );
            obj.insert(
                "ParentPrimaryImageTag".into(),
                serde_json::json!(primary_tag),
            );
        }
        if let Some(logo_tag) = context.logo_tag.as_deref() {
            obj.insert(
                "ParentLogoItemId".into(),
                serde_json::json!(series_id.to_string()),
            );
            obj.insert("ParentLogoImageTag".into(), serde_json::json!(logo_tag));
        }
        obj.remove("ParentThumbItemId");
        obj.remove("ParentThumbImageTag");
        if let Some(thumb_tag) = context.thumb_tag.as_deref() {
            obj.insert(
                "ParentThumbItemId".into(),
                serde_json::json!(series_id.to_string()),
            );
            obj.insert("ParentThumbImageTag".into(), serde_json::json!(thumb_tag));
        }
        if !context.backdrop_tags.is_empty() {
            obj.insert(
                "ParentBackdropItemId".into(),
                serde_json::json!(series_id.to_string()),
            );
            obj.insert(
                "ParentBackdropImageTags".into(),
                serde_json::json!(context.backdrop_tags),
            );
        }
    }
}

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
    )
    .await
}

pub(crate) async fn queue_series_metadata_item(
    queue: &mut MetadataWorkQueue,
    id: uuid::Uuid,
    name: impl Into<String>,
    year: Option<i32>,
    force_title_search: bool,
) -> anyhow::Result<()> {
    queue
        .push(QueuedMetadataItem {
            id,
            name: name.into(),
            year,
            item_type: "Series".into(),
            media_path: None,
            media_read_path: None,
            nfo_path: None,
            image_paths: Vec::new(),
            force_title_search,
        })
        .await
}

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
            force_title_search: false,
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
    let type_options = matching_type_options(lib_opts, item_type);
    let (metadata_fetcher_order, metadata_fetchers_configured) = type_options
        .as_ref()
        .map(|opts| configured_fetcher_order(opts, "MetadataFetcherOrder", "MetadataFetchers"))
        .unwrap_or_default();
    let (image_fetcher_order, image_fetchers_configured) = type_options
        .as_ref()
        .map(|opts| configured_fetcher_order(opts, "ImageFetcherOrder", "ImageFetchers"))
        .unwrap_or_default();
    let disabled_readers = string_array(lib_opts, "DisabledLocalMetadataReaders");
    let local_reader_order = string_array(lib_opts, "LocalMetadataReaderOrder");
    let nfo_reader_enabled = !disabled_readers
        .iter()
        .any(|name| name.eq_ignore_ascii_case("Nfo"))
        && (local_reader_order.is_empty()
            || local_reader_order
                .iter()
                .any(|name| name.eq_ignore_ascii_case("Nfo")));

    emby_metadata::scraper::ScrapeOptions {
        read_local_metadata: nfo_reader_enabled,
        save_local_metadata: lib_opts
            .get("SaveLocalMetadata")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // Video previews are independent media work. The post-scan worker
        // handles this option even when metadata fetching is disabled, and
        // avoids the old duplicate extraction through the scraper.
        extract_chapter_images: false,
        chapter_interval_secs: 0,
        metadata_fetcher_order,
        metadata_fetchers_configured,
        image_fetcher_order,
        image_fetchers_configured,
        force_title_search: false,
    }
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

    let Some(type_options) = matching_type_options(lib_opts, item_type) else {
        return false;
    };
    // Emby's default TypeOptions contains an empty ImageOptions list. That
    // means "use the type defaults", not "disable every image type". An
    // explicit Primary entry with Limit=0 is the only configuration that
    // disables automatic primary-image recovery.
    let primary_enabled = match type_options
        .get("ImageOptions")
        .and_then(serde_json::Value::as_array)
    {
        Some(options) if !options.is_empty() => options.iter().any(|option| {
            option
                .get("Type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|image_type| image_type.eq_ignore_ascii_case("Primary"))
                && option
                    .get("Limit")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(1)
                    > 0
        }),
        _ => true,
    };
    primary_enabled
        && !configured_fetcher_order(type_options, "ImageFetcherOrder", "ImageFetchers")
            .0
            .is_empty()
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

    let Some(type_options) = matching_type_options(lib_opts, item_type) else {
        return true;
    };
    let (fetchers, configured) =
        configured_fetcher_order(type_options, "MetadataFetcherOrder", "MetadataFetchers");
    !configured
        || fetchers
            .iter()
            .any(|fetcher| fetcher.eq_ignore_ascii_case("TheTvDb"))
}

pub(crate) fn matching_type_options<'a>(
    lib_opts: &'a serde_json::Value,
    item_type: &str,
) -> Option<&'a serde_json::Value> {
    lib_opts
        .get("TypeOptions")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|opts| {
                    opts.get("Type")
                        .and_then(|v| v.as_str())
                        .map(|t| t.eq_ignore_ascii_case(item_type))
                        .unwrap_or(false)
                })
                .or_else(|| arr.first())
        })
}

pub(crate) fn configured_fetcher_order(
    type_options: &serde_json::Value,
    order_key: &str,
    enabled_key: &str,
) -> (Vec<String>, bool) {
    let explicit_order = type_options
        .get(order_key)
        .and_then(serde_json::Value::as_array)
        .map(|_| string_array(type_options, order_key));
    let enabled = type_options
        .get(enabled_key)
        .and_then(serde_json::Value::as_array)
        .map(|_| string_array(type_options, enabled_key));
    let is_explicitly_configured = explicit_order.is_some() || enabled.is_some();

    let selected = match (explicit_order, enabled) {
        (Some(order), Some(enabled)) if !order.is_empty() => order
            .into_iter()
            .filter(|name| {
                enabled
                    .iter()
                    .any(|configured| configured.eq_ignore_ascii_case(name))
            })
            .collect(),
        (Some(_), Some(enabled)) | (None, Some(enabled)) => enabled,
        (Some(order), None) => order,
        (None, None) => Vec::new(),
    };

    (selected, is_explicitly_configured)
}

pub(crate) fn string_array(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) const SERIES_SEARCH_IDENTITY_VERSION: i64 = 1;

pub(crate) async fn ensure_series_item(
    pool: &emby_db::PgPool,
    library_id: uuid::Uuid,
    name: &str,
    search_name: &str,
    year: Option<i32>,
) -> anyhow::Result<HierarchyItem> {
    if let Some(row) =
        emby_db::repo::items::find_synthetic_series_by_name_and_year(pool, library_id, name, year)
            .await?
    {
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
            needs_scrape: row.provider_ids == serde_json::json!({}) || search_changed,
            force_title_search: search_changed,
            display_name: Some(row.name),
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
    })
}

pub(crate) async fn ensure_season_item(
    pool: &emby_db::PgPool,
    library_id: uuid::Uuid,
    series_id: uuid::Uuid,
    series_name: &str,
    season_number: Option<i32>,
) -> anyhow::Result<HierarchyItem> {
    let season_name = season_number
        .map(|n| format!("Season {n}"))
        .unwrap_or_else(|| "Season Unknown".into());
    let season_extra = serde_json::json!({
        "SeriesName": series_name,
        "SeasonName": season_name,
    });
    let series_image_context = series_image_context(pool, series_id).await?;
    let mut season_extra = season_extra;
    apply_series_image_context(&mut season_extra, series_id, &series_image_context);

    if let Some(season) = season_number {
        if let Some(row) = emby_db::repo::items::find_synthetic_season_by_number(
            pool, library_id, series_id, season,
        )
        .await?
        {
            let display_name = if row.provider_ids == serde_json::json!({}) {
                season_name.clone()
            } else {
                row.name.clone()
            };
            let mut merged_extra = row.extra_data.clone();
            let before = merged_extra.clone();
            if !merged_extra.is_object() {
                merged_extra = serde_json::json!({});
            }
            if let Some(obj) = merged_extra.as_object_mut() {
                obj.insert("SeriesName".into(), serde_json::json!(series_name));
                obj.insert("SeasonName".into(), serde_json::json!(display_name));
            }
            apply_series_image_context(&mut merged_extra, series_id, &series_image_context);
            if merged_extra != before {
                let update = emby_db::repo::items::MediaItemUpdate {
                    extra_data: Some(merged_extra),
                    ..Default::default()
                };
                emby_db::repo::items::update_metadata(pool, row.id, &update).await?;
            }
            return Ok(HierarchyItem {
                id: row.id,
                needs_scrape: row.provider_ids == serde_json::json!({}),
                force_title_search: false,
                display_name: Some(display_name),
            });
        }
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
    })
}
