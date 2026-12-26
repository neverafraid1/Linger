use super::*;

type FolderLocalAssets = (Option<PathBuf>, Vec<PathBuf>);
type FolderLocalAssetCache = std::collections::HashMap<(PathBuf, &'static str), FolderLocalAssets>;

#[derive(Default)]
pub(super) struct TvScanHierarchyCache {
    series: std::collections::HashMap<SeriesScanKey, HierarchyItem>,
    seasons: std::collections::HashMap<(i64, Option<i32>), HierarchyItem>,
    folder_local: FolderLocalAssetCache,
}

pub(super) struct ResolvedTvHierarchy {
    pub(super) episode: ParsedEpisodeName,
    pub(super) series: HierarchyItem,
    pub(super) season: HierarchyItem,
    pub(super) series_display_name: String,
    pub(super) season_display_name: String,
}

/// Discover `tvshow.nfo` / `season.nfo` and folder-level artwork (`poster.*`,
/// `fanart.*`, `clearlogo.*`, `banner.*`, `thumb.*`, `landscape.*`, etc.) in a
/// TV Series or Season directory.
async fn discover_tv_folder_local_metadata(
    dir: &Path,
    item_type: &str,
) -> std::io::Result<FolderLocalAssets> {
    let expected_nfo = if item_type.eq_ignore_ascii_case("Series") {
        "tvshow.nfo"
    } else if item_type.eq_ignore_ascii_case("Season") {
        "season.nfo"
    } else {
        return Ok((None, Vec::new()));
    };
    let mut entries =
        run_mount_probe_with_timeout(MOUNT_PROBE_TIMEOUT, "TV folder", tokio::fs::read_dir(dir))
            .await?;
    let mut nfo_path = None;
    let mut image_paths = Vec::new();
    while let Some(entry) =
        run_mount_probe_with_timeout(MOUNT_PROBE_TIMEOUT, "TV folder entry", entries.next_entry())
            .await?
    {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if nfo_path.is_none() && file_name.eq_ignore_ascii_case(expected_nfo) {
            nfo_path = Some(path);
            continue;
        }
        if emby_scanner::scanner::is_tv_folder_artwork(&path, item_type) {
            image_paths.push(path);
        }
    }
    image_paths.sort();
    Ok((nfo_path, image_paths))
}

async fn cached_tv_folder_local(
    cache: &mut TvScanHierarchyCache,
    dir: Option<&PathBuf>,
    kind: &'static str,
) -> Result<FolderLocalAssets, ScanReadError> {
    let Some(dir) = dir else {
        return Ok((None, Vec::new()));
    };
    let key = (dir.clone(), kind);
    if let Some(cached) = cache.folder_local.get(&key) {
        return Ok(cached.clone());
    }
    let discovered = discover_tv_folder_local_metadata(dir, kind)
        .await
        .map_err(|error| ScanReadError::new(dir, error))?;
    cache.folder_local.insert(key, discovered.clone());
    Ok(discovered)
}

pub(super) fn changed_assets(
    scan: &LibraryScan,
    nfo: Option<&PathBuf>,
    images: &[PathBuf],
) -> FolderLocalAssets {
    let nfo = nfo
        .filter(|path| scan.changed_sidecars.contains(*path))
        .cloned();
    let images = images
        .iter()
        .filter(|path| scan.changed_sidecars.contains(*path))
        .cloned()
        .collect();
    (nfo, images)
}

async fn enqueue_folder(
    scan: &LibraryScan,
    queue: &mut MetadataWorkQueue,
    needs_scrape: bool,
    mut item: QueuedMetadataItem,
) -> anyhow::Result<()> {
    let (nfo, images) = changed_assets(scan, item.nfo_path.as_ref(), &item.image_paths);
    if !needs_scrape {
        if nfo.is_none() && images.is_empty() {
            return Ok(());
        }
        item.nfo_path = nfo;
        item.image_paths = images.clone();
        item.metadata = MetadataPlan::LocalSidecars;
        item.force_title_search = false;
    }
    item.replace_local_image_paths = images;
    queue.push(item).await?;
    Ok(())
}

pub(super) async fn resolve_tv_episode_hierarchy(
    scan: &LibraryScan,
    file_stem: &str,
    media_path: &Path,
    enqueue_metadata: bool,
    prefer_parsed_unscraped_name: bool,
    cache: &mut TvScanHierarchyCache,
    new_items: &mut MetadataWorkQueue,
) -> anyhow::Result<ResolvedTvHierarchy> {
    let state = &scan.state;
    let library_id = scan.lib.id;
    let opts = &scan.opts;
    let library_paths = &scan.library_paths;
    let read_series_local_metadata = scan.read_series_local_metadata;
    let is_incremental_scan = scan.is_incremental_scan;
    let episode = parse_episode_name_for_path(file_stem, media_path, library_paths);
    let (series_nfo, series_images) =
        cached_tv_folder_local(cache, episode.series_dir.as_ref(), "Series").await?;
    let (season_nfo, season_images) =
        cached_tv_folder_local(cache, episode.season_dir.as_ref(), "Season").await?;

    let series_key = series_scan_key(&episode);
    let series = if let Some(series) = cache.series.get(&series_key) {
        series.clone()
    } else {
        let mut series = ensure_series_item(
            &state.db,
            library_id,
            &episode.series_name,
            &episode.series_search_name,
            episode.year,
            episode.series_dir.as_deref(),
            series_nfo.as_deref(),
            read_series_local_metadata,
        )
        .await?;
        if prefer_parsed_unscraped_name
            && (!series.has_provider_ids || series.display_name.is_none())
        {
            series.display_name = Some(episode.series_name.clone());
        }
        series.needs_scrape =
            series.needs_metadata_or_artwork("Series", opts, &series_images, is_incremental_scan);
        cache.series.insert(series_key, series.clone());
        series
    };

    let series_display_name = series
        .display_name
        .clone()
        .unwrap_or_else(|| episode.series_name.clone());
    let season_key = (series.id, episode.season_number);
    let season = if let Some(season) = cache.seasons.get(&season_key) {
        season.clone()
    } else {
        let resolved = ensure_season_item(
            &state.db,
            library_id,
            series.id,
            &series_display_name,
            episode.season_number,
            episode.season_dir.as_deref(),
        )
        .await?;
        let season = HierarchyItem {
            needs_scrape: resolved.needs_metadata_or_artwork(
                "Season",
                opts,
                &season_images,
                is_incremental_scan,
            ),
            ..resolved
        };
        cache.seasons.insert(season_key, season.clone());
        season
    };

    let season_display_name = season
        .display_name
        .clone()
        .unwrap_or_else(|| season_display_name(episode.season_number));
    if enqueue_metadata {
        enqueue_folder(
            scan,
            new_items,
            series.needs_scrape,
            QueuedMetadataItem {
                id: series.id,
                name: episode.series_search_name.clone(),
                year: episode.year,
                item_type: "Series".into(),
                media_path: episode.series_dir.clone(),
                nfo_path: series_nfo,
                image_paths: series_images,
                force_title_search: series.force_title_search,
                ..Default::default()
            },
        )
        .await?;
        enqueue_folder(
            scan,
            new_items,
            season.needs_scrape,
            QueuedMetadataItem {
                id: season.id,
                name: season_display_name.clone(),
                item_type: "Season".into(),
                media_path: episode.season_dir.clone(),
                nfo_path: season_nfo,
                image_paths: season_images,
                ..Default::default()
            },
        )
        .await?;
    }

    Ok(ResolvedTvHierarchy {
        episode,
        series,
        season,
        series_display_name,
        season_display_name,
    })
}
