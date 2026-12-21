//! 刮削引擎 — 多刮削源、优先级合并、NFO 写入、章节图提取。
//!
//! 调用流程：
//!   1. 读取 TypeOptions 确定刮削源顺序（NFO > TMDB > TVDB，可配置）
//!   2. 如果媒体文件旁有 NFO，优先读取（priority=0）
//!   3. 按优先级顺序调用各 provider 搜索 + 获取元数据
//!   4. 用 merge 引擎合并所有结果（高优先级字段覆盖低优先级）
//!   5. 下载图片（poster / backdrop）
//!   6. 更新数据库
//!   7. 如果 SaveLocalMetadata=true，写入 NFO 文件
//!   8. 如果 ExtractChapterImagesDuringLibraryScan=true，提取章节图

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use futures::{StreamExt, stream};
use sqlx::PgPool;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::images::download_image;
use crate::merge::merge;
use crate::provider::{
    EpisodeCatalogEntry, MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery,
    PersonInfo, RemoteImageResult, shared_http_client,
};
use emby_db::repo::{
    episode_catalog::{RemoteEpisodeCatalogEntry, replace_series_catalog},
    items::{
        MediaItemUpdate, canonical_hierarchy_version_id, entity_id_for_version, update_metadata,
    },
    people::{PersonStub, claim_metadata_refreshes, complete_metadata_refresh, upsert_stubs},
};
use emby_scanner::nfo_writer::{NfoWriteActor, NfoWriteData, nfo_path_for_media, write_nfo};

/// 刮削选项，从媒体库 LibraryOptions 读取
#[derive(Debug, Clone)]
pub struct ScrapeOptions {
    /// 是否读取本地元数据（NFO reader）。Emby 默认启用；可由媒体库配置禁用。
    pub read_local_metadata: bool,
    /// 是否将元数据写入 NFO 文件（SaveLocalMetadata）
    pub save_local_metadata: bool,
    /// 是否提取章节图（ExtractChapterImagesDuringLibraryScan）
    pub extract_chapter_images: bool,
    /// 章节图提取间隔秒数（ThumbnailImagesIntervalSeconds，0=仅提取已有章节）
    pub chapter_interval_secs: u32,
    /// 刮削源顺序，如 ["TheMovieDb", "TheTvDb"]（来自 TypeOptions）。
    /// 当 `metadata_fetchers_configured` 为 false 时，空数组表示调用方没有
    /// 指定下载器，保留旧的默认源行为；为 true 时则表示用户明确关闭全部。
    pub metadata_fetcher_order: Vec<String>,
    pub metadata_fetchers_configured: bool,
    /// 图片源顺序，如 ["TheMovieDb", "FanArt"]（来自 TypeOptions）。
    /// 与元数据下载器相同，需要区分缺省和用户明确关闭全部的空数组。
    pub image_fetcher_order: Vec<String>,
    pub image_fetchers_configured: bool,
    /// Scanner-only repair mode: ignore a previously scraped provider identity
    /// after the parser's stable title/search hint changes.
    pub force_title_search: bool,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        Self {
            read_local_metadata: false,
            save_local_metadata: false,
            extract_chapter_images: false,
            chapter_interval_secs: 0,
            metadata_fetcher_order: Vec::new(),
            metadata_fetchers_configured: false,
            image_fetcher_order: Vec::new(),
            image_fetchers_configured: false,
            force_title_search: false,
        }
    }
}

/// 单个刮削源
pub struct ScrapeSource<'a> {
    pub name: &'a str,
    pub priority: u32,
    pub provider: &'a dyn MetadataProvider,
}

/// 刮削一个媒体项（完整流程）。
///
/// - `providers`: 按优先级排列的刮削源列表（priority 越小越优先）
/// - `media_path`: 本地条目文件路径（用于读写 NFO、本地图片匹配）
/// - `media_read_path`: 真实媒体读取路径（用于章节图提取；STRM 时为解析后的目标）
/// - `ffmpeg_path` / `ffprobe_path`: FFmpeg 路径（章节图提取用）
pub async fn scrape_item(
    pool: &PgPool,
    item_id: Uuid,
    name: &str,
    year: Option<i32>,
    item_type: &str,
    provider: &dyn MetadataProvider,
    cache_dir: &Path,
    language: Option<&str>,
    proxy_url: Option<&str>,
) -> anyhow::Result<()> {
    scrape_item_full(
        pool,
        item_id,
        name,
        year,
        item_type,
        &[ScrapeSource {
            name: provider.name(),
            priority: provider.priority(),
            provider,
        }],
        None,
        None,
        &[],
        None,
        None,
        None,
        &[],
        cache_dir,
        language,
        proxy_url,
        &ScrapeOptions::default(),
    )
    .await
}

/// 完整刮削流程，支持多刮削源、NFO 读写、章节图提取。
#[allow(clippy::too_many_arguments)]
pub async fn scrape_item_full(
    pool: &PgPool,
    item_id: Uuid,
    name: &str,
    year: Option<i32>,
    item_type: &str,
    providers: &[ScrapeSource<'_>],
    media_path: Option<&Path>,
    nfo_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    media_read_path: Option<&Path>,
    ffmpeg_path: Option<&Path>,
    ffprobe_path: Option<&Path>,
    ffmpeg_environment: &[(String, String)],
    cache_dir: &Path,
    language: Option<&str>,
    proxy_url: Option<&str>,
    options: &ScrapeOptions,
) -> anyhow::Result<()> {
    let mut item_id = item_id;
    let media_type = match item_type {
        "Movie" => MediaType::Movie,
        "Series" => MediaType::Series,
        "Season" => MediaType::Season,
        "Episode" => MediaType::Episode,
        _ => MediaType::Movie,
    };

    let lang = language.unwrap_or("zh-CN");

    // ── Step 1: 读取 NFO（priority=0，最高优先级）──────────────────────
    let mut all_results: Vec<(u32, MetadataResult)> = Vec::new();

    if options.read_local_metadata {
        let discovered_nfo = nfo_path
            .map(Path::to_path_buf)
            .or_else(|| media_path.map(nfo_path_for_media));
        if let Some(nfo_path) = discovered_nfo.as_ref() {
            let exists = match tokio::fs::try_exists(nfo_path).await {
                Ok(exists) => exists,
                Err(error) => {
                    warn!(
                        path = %nfo_path.display(),
                        %error,
                        "Failed to check whether NFO file exists"
                    );
                    false
                }
            };
            if exists {
                match emby_scanner::nfo::parse_file(nfo_path).await {
                    Ok(nfo) => {
                        info!("Found NFO for '{}': {}", name, nfo_path.display());
                        let result = nfo_to_metadata_result(nfo);
                        all_results.push((0, result));
                    }
                    Err(e) => warn!("Failed to parse NFO {}: {e}", nfo_path.display()),
                }
            }
        }
    }

    // ── Step 2: 按优先级顺序调用各 provider ──────────────────────────
    // 确定实际使用的 provider 顺序（按 metadata_fetcher_order 配置）
    let ordered_providers = order_sources(
        providers,
        &options.metadata_fetcher_order,
        !options.metadata_fetchers_configured,
    );

    // 已从 NFO 获取的 provider_ids，可用于直接查找
    let nfo_provider_ids: HashMap<String, String> = all_results
        .first()
        .map(|(_, r)| r.provider_ids.clone())
        .unwrap_or_default();
    if options.force_title_search {
        emby_db::repo::items::reset_provider_identity_for_version(pool, item_id).await?;
    }
    let existing_provider_ids = item_provider_ids(pool, item_id).await?;
    let (fallback_search_name, fallback_search_year) =
        metadata_search_query_hint(name, year, media_path);
    let nfo_hint = all_results.first().map(|(_, result)| result);
    let search_name = nfo_hint
        .and_then(|result| result.title.as_deref())
        .filter(|title| !title.trim().is_empty())
        .map(str::to_string)
        .unwrap_or(fallback_search_name);
    let search_year = nfo_hint
        .and_then(|result| result.year)
        .or(fallback_search_year);
    let mut remote_provider_resolved = false;

    for (source_index, src) in ordered_providers.iter().enumerate() {
        if !src.provider.supports(media_type) {
            continue;
        }
        if matches!(src.name, "FanArt" | "Fanart" | "fanart.tv") {
            continue;
        }

        // Results from an earlier provider in this same scrape can carry a
        // cross-provider ID (for example TMDB -> IMDb). Keep it available to
        // the later provider instead of reducing each provider to an isolated
        // title search.
        let discovered_provider_ids: HashMap<String, String> = all_results
            .iter()
            .flat_map(|(_, result)| result.provider_ids.iter())
            .filter(|(_, id)| !id.trim().is_empty())
            .fold(existing_provider_ids.clone(), |mut ids, (provider, id)| {
                ids.entry(provider.clone()).or_insert_with(|| id.clone());
                ids
            });

        // 如果 NFO 里有该 provider 的 ID，直接用 ID 获取（跳过搜索）
        let provider_key = match src.name {
            "TheMovieDb" => match media_type {
                MediaType::Season | MediaType::Episode => {
                    if let Some(id) = nfo_provider_ids
                        .get("Tmdb")
                        .filter(|id| tmdb_id_matches_media_type(id, media_type))
                        .cloned()
                    {
                        Some(id)
                    } else if let Some(id) = existing_provider_ids
                        .get("Tmdb")
                        .filter(|id| tmdb_id_matches_media_type(id, media_type))
                        .cloned()
                    {
                        Some(id)
                    } else {
                        tmdb_hierarchy_provider_key(pool, item_id, media_type).await?
                    }
                }
                _ => {
                    if let Some(id) = nfo_provider_ids.get("Tmdb").cloned() {
                        Some(id)
                    } else if let Some(id) = existing_provider_ids.get("Tmdb").cloned() {
                        Some(id)
                    } else if let Some(id) = discovered_provider_ids.get("Tmdb").cloned() {
                        Some(id)
                    } else {
                        tmdb_hierarchy_provider_key(pool, item_id, media_type).await?
                    }
                }
            },
            "TheTvDb" => {
                if let Some(id) = nfo_provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else if let Some(id) = existing_provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else if let Some(id) = discovered_provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else {
                    tvdb_hierarchy_provider_key(pool, item_id, media_type).await?
                }
            }
            _ => None,
        };

        if provider_key.is_none()
            && matches!(media_type, MediaType::Season | MediaType::Episode)
            && matches!(src.name, "TheMovieDb" | "TheTvDb")
        {
            debug!(
                "Skipping {} search for '{}' because season/episode metadata requires parent provider ids",
                src.name, name
            );
            continue;
        }

        // Do not merge independent title searches from different providers.
        // Once one source has identified a work, a later source must be
        // reached through an explicit cross-provider identity.
        let has_safe_search_crosswalk = src.name == "TheTvDb"
            && media_type == MediaType::Movie
            && discovered_provider_ids
                .get("Imdb")
                .is_some_and(|id| !id.trim().is_empty());
        if provider_key.is_none() && remote_provider_resolved && !has_safe_search_crosswalk {
            debug!(
                "Skipping unverified {} title search for '{}' after another source resolved it",
                src.name, name
            );
            continue;
        }

        let meta = if let Some(ref ext_id) = provider_key {
            debug!("Using NFO provider ID {} for '{}'", ext_id, src.name);
            match src
                .provider
                .get_metadata(ext_id, media_type, Some(lang))
                .await
            {
                Ok(m) => Some(m),
                Err(emby_core::error::AppError::NotFound(message)) => {
                    debug!(
                        "{} has no metadata for '{}' (id={}): {}",
                        src.name, name, ext_id, message
                    );
                    None
                }
                Err(e) => {
                    warn!(
                        "{} get_metadata failed for '{}' (id={}): {e}",
                        src.name, name, ext_id
                    );
                    None
                }
            }
        } else {
            // 搜索
            let query = MetadataSearchQuery {
                name: search_name.clone(),
                year: search_year,
                media_type: Some(media_type),
                provider_ids: discovered_provider_ids,
                language: Some(lang.to_string()),
                ..Default::default()
            };
            match src.provider.search(&query).await {
                Ok(results) => {
                    if let Some(first) = results.into_iter().next() {
                        info!(
                            "'{}' → {} #{} '{}'",
                            name, src.name, first.external_id, first.name
                        );
                        match src
                            .provider
                            .get_metadata(&first.external_id, media_type, Some(lang))
                            .await
                        {
                            Ok(m) => Some(m),
                            Err(e) => {
                                warn!("{} get_metadata failed: {e}", src.name);
                                None
                            }
                        }
                    } else {
                        debug!("No {} results for '{}'", src.name, name);
                        None
                    }
                }
                Err(e) => {
                    warn!("{} search failed for '{}': {e}", src.name, name);
                    None
                }
            }
        };

        if let Some(m) = meta {
            remote_provider_resolved = true;
            // Emby's per-library fetcher order is authoritative. Provider
            // implementation priorities are only defaults, so rank each
            // configured source by the resolved order while keeping local NFO
            // at zero. The legacy single-provider helper has no configured
            // list and retains its implementation priority.
            let result_priority = metadata_result_priority(options, source_index, src.priority);
            all_results.push((result_priority, m));
        }
    }

    if all_results.is_empty() {
        // Without a trusted provider identity there is no safe way to join a
        // newly found file to another work. Local artwork can still be stored
        // against its provisional entity.
        let (mut image_tags_map, mut backdrop_tag_values) =
            existing_image_tags(pool, item_id).await?;
        apply_local_images(
            pool,
            item_id,
            media_path,
            local_image_paths,
            &mut image_tags_map,
            &mut backdrop_tag_values,
        )
        .await;
        debug!("No metadata found for '{}'", name);
        if image_tags_map.is_empty() && backdrop_tag_values.is_empty() {
            return Ok(());
        }
        update_metadata(
            pool,
            item_id,
            &MediaItemUpdate {
                image_tags: (!image_tags_map.is_empty()).then(|| serde_json::json!(image_tags_map)),
                backdrop_image_tags: (!backdrop_tag_values.is_empty())
                    .then(|| serde_json::json!(backdrop_tag_values)),
                ..Default::default()
            },
        )
        .await?;
        info!("Imported local images for '{}'", name);
        return Ok(());
    }

    // ── Step 3: 合并所有结果 ──────────────────────────────────────────
    let merged = merge(&all_results);
    info!(
        "Merged metadata for '{}' from {} sources",
        name,
        all_results.len()
    );

    // Bind the file version to its canonical work before importing artwork.
    // This makes two parallel version scrapes share one entity, normalized
    // identity mapping, image records, and cache filename prefix.
    let provider_ids_json =
        serde_json::to_value(&merged.provider_ids).unwrap_or(serde_json::json!({}));
    item_id = update_metadata(
        pool,
        item_id,
        &MediaItemUpdate {
            provider_ids: Some(provider_ids_json.clone()),
            ..Default::default()
        },
    )
    .await?;
    let image_entity_id = entity_id_for_version(pool, item_id).await?.ok_or_else(|| {
        anyhow::anyhow!("Media version {item_id} disappeared during metadata scrape")
    })?;
    // Metadata-only refreshes preserve cached artwork. Load it only after the
    // canonical merge; successful remote scrapes previously checked the
    // provisional entity first and immediately discarded that result.
    let (mut image_tags_map, mut backdrop_tag_values) = existing_image_tags(pool, item_id).await?;

    apply_local_images(
        pool,
        item_id,
        media_path,
        local_image_paths,
        &mut image_tags_map,
        &mut backdrop_tag_values,
    )
    .await;

    // ── Step 4: 写入本地图片，并用远端图片补齐缺失类型 ────────────────
    let client = build_http_client(proxy_url)?;
    let image_providers = order_sources(
        providers,
        &options.image_fetcher_order,
        !options.image_fetchers_configured,
    );
    for src in &image_providers {
        if image_requirements_satisfied(&image_tags_map, &backdrop_tag_values) {
            break;
        }
        let Some(ext_id) = image_external_id(pool, item_id, media_type, src.name, &merged).await?
        else {
            continue;
        };
        let images = match src.provider.get_images(&ext_id, media_type).await {
            Ok(images) => images,
            Err(emby_core::error::AppError::NotFound(message)) => {
                debug!(
                    "{} has no images for '{}' (id={}): {}",
                    src.name, name, ext_id, message
                );
                continue;
            }
            Err(e) => {
                warn!(
                    "{} get_images failed for '{}' (id={}): {e}",
                    src.name, name, ext_id
                );
                continue;
            }
        };

        for image_type in ["Primary", "Logo", "Thumb", "Banner"] {
            if image_tags_map.contains_key(image_type) {
                continue;
            }
            if let Some(img) = best_remote_image(&images, image_type, lang) {
                match download_image(&client, &img.url, cache_dir).await {
                    Ok(stored) => {
                        if let Err(error) = upsert_image(
                            pool,
                            image_entity_id,
                            image_type,
                            0,
                            &stored.path,
                            &stored.tag,
                            img.width,
                            img.height,
                        )
                        .await
                        {
                            warn!("Failed to store {image_type} for '{}': {error}", name);
                        } else {
                            image_tags_map.insert(image_type.to_string(), stored.tag);
                        }
                    }
                    Err(e) => warn!("Failed to download {image_type} for '{}': {e}", name),
                }
            }
        }

        if backdrop_tag_values.is_empty() {
            if let Some(img) = best_remote_image(&images, "Backdrop", lang) {
                match download_image(&client, &img.url, cache_dir).await {
                    Ok(stored) => {
                        if let Err(error) = upsert_image(
                            pool,
                            image_entity_id,
                            "Backdrop",
                            0,
                            &stored.path,
                            &stored.tag,
                            img.width,
                            img.height,
                        )
                        .await
                        {
                            warn!("Failed to store backdrop for '{}': {error}", name);
                        } else {
                            backdrop_tag_values.push(stored.tag);
                        }
                    }
                    Err(e) => warn!("Failed to download backdrop for '{}': {e}", name),
                }
            }
        }
    }

    let image_tags = serde_json::to_value(&image_tags_map).unwrap_or(serde_json::json!({}));
    let backdrop_tags = serde_json::to_value(&backdrop_tag_values).unwrap_or(serde_json::json!([]));

    // ── Step 5: 构建数据库更新 ────────────────────────────────────────
    let external_urls = build_external_urls(&merged, media_type);
    let series_image_tags = image_tags.clone();
    let series_backdrop_tags = backdrop_tags.clone();

    let people_arr: Vec<serde_json::Value> = merged
        .actors
        .iter()
        .map(|a| {
            let person_id = person_id(a);
            let primary_image_tag = a.image_url.as_deref().map(stable_tag);
            serde_json::json!({
                "Name": a.name,
                "Id": person_id,
                "Role": a.role,
                "Type": "Actor",
                "SortOrder": a.order,
                "PrimaryImageTag": primary_image_tag,
                "ImageUrl": a.image_url,
                "ProviderIds": a.provider_ids,
            })
        })
        .chain(merged.directors.iter().map(|d| {
            let person_id = person_id(d);
            let primary_image_tag = d.image_url.as_deref().map(stable_tag);
            serde_json::json!({
                "Name": d.name,
                "Id": person_id,
                "Role": "Director",
                "Type": "Director",
                "PrimaryImageTag": primary_image_tag,
                "ImageUrl": d.image_url,
                "ProviderIds": d.provider_ids,
            })
        }))
        .chain(merged.writers.iter().map(|w| {
            let person_id = person_id(w);
            let primary_image_tag = w.image_url.as_deref().map(stable_tag);
            serde_json::json!({
                "Name": w.name,
                "Id": person_id,
                "Role": w.role,
                "Type": "Writer",
                "PrimaryImageTag": primary_image_tag,
                "ImageUrl": w.image_url,
                "ProviderIds": w.provider_ids,
            })
        }))
        .collect();

    let genres = serde_json::to_value(&merged.genres).unwrap_or(serde_json::json!([]));
    let studios = serde_json::to_value(&merged.studios).unwrap_or(serde_json::json!([]));
    let tags = serde_json::to_value(&merged.tags).unwrap_or(serde_json::json!([]));

    let premiere_date = parse_metadata_date(merged.premiere_date.as_deref());
    let end_date = parse_metadata_date(merged.end_date.as_deref());
    let run_time_ticks = merged
        .runtime_minutes
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes as i64 * 60 * 10_000_000);
    let extra_data = metadata_extra_data(&merged);

    let update = MediaItemUpdate {
        name: merged.title.clone(),
        original_title: merged.original_title.clone(),
        sort_name: merged
            .sort_title
            .clone()
            .or_else(|| merged.title.as_ref().map(|t| t.to_lowercase())),
        overview: merged.overview.clone(),
        tagline: merged.tagline.clone(),
        production_year: merged.year,
        community_rating: merged.community_rating,
        official_rating: merged.official_rating.clone(),
        premiere_date,
        end_date,
        run_time_ticks,
        index_number: merged.episode_number,
        parent_index_number: merged.season_number,
        provider_ids: Some(provider_ids_json),
        image_tags: Some(image_tags),
        backdrop_image_tags: Some(backdrop_tags),
        people: Some(serde_json::Value::Array(people_arr.clone())),
        genres: Some(genres),
        studios: Some(studios),
        tags: Some(tags),
        external_urls: Some(external_urls),
        extra_data,
        ..Default::default()
    };

    let metadata_item_id = update_metadata(pool, item_id, &update).await?;
    let hierarchy_item_id = canonical_hierarchy_version_id(pool, metadata_item_id)
        .await?
        .unwrap_or(metadata_item_id);
    materialize_people(
        pool,
        metadata_item_id,
        &merged,
        &ordered_providers,
        cache_dir,
        lang,
        proxy_url,
    )
    .await;
    if item_type == "Series" {
        if let Err(error) = persist_series_episode_catalog(
            pool,
            hierarchy_item_id,
            &ordered_providers,
            &merged,
            lang,
        )
        .await
        {
            warn!("Failed to refresh remote episode catalogue for '{name}': {error}");
        }
        if let Some(series_name) = merged.title.as_deref() {
            propagate_series_metadata(
                pool,
                hierarchy_item_id,
                series_name,
                &series_image_tags,
                &series_backdrop_tags,
            )
            .await?;
        }
    }
    if item_type == "Season" {
        if let Some(season_name) = merged.title.as_deref() {
            propagate_season_name(pool, hierarchy_item_id, season_name).await?;
        }
    }
    info!("Scraped '{}' successfully", name);

    // ── Step 6: 写入 NFO（SaveLocalMetadata）─────────────────────────
    if options.save_local_metadata {
        if let Some(mpath) = media_path {
            let nfo_path = nfo_path_for_media(mpath);
            let nfo_data = build_nfo_data(&merged, item_type, &people_arr);
            write_nfo(&nfo_path, &nfo_data).await?;
            info!("Wrote NFO: {}", nfo_path.display());
        }
    }

    // ── Step 7: 提取章节图（ExtractChapterImagesDuringLibraryScan）────
    if options.extract_chapter_images {
        let chapter_media_path = media_read_path.or(media_path);
        if let (Some(mpath), Some(ffmpeg), Some(ffprobe)) =
            (chapter_media_path, ffmpeg_path, ffprobe_path)
        {
            match emby_media::chapters::extract_chapter_images(
                ffmpeg,
                mpath,
                ffprobe,
                ffmpeg_environment,
                cache_dir,
                item_id,
                if options.chapter_interval_secs > 0 {
                    Some(options.chapter_interval_secs)
                } else {
                    None
                },
            )
            .await
            {
                Ok(chapters) if !chapters.is_empty() => {
                    // 把章节信息写入数据库 extra_data
                    let chapters_json: Vec<serde_json::Value> = chapters.iter().map(|c| serde_json::json!({
                        "StartPositionTicks": c.start_position_ticks,
                        "Name": c.title,
                        "ImageTag": c.image_tag,
                        "MarkerType": "Chapter",
                        "ChapterIndex": c.index,
                        "ImagePath": c.image_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                    })).collect();

                    sqlx::query("UPDATE media_versions SET chapters = $2 WHERE id = $1")
                        .bind(item_id)
                        .bind(serde_json::Value::Array(chapters_json))
                        .execute(pool)
                        .await?;

                    info!("Extracted {} chapter images for '{}'", chapters.len(), name);
                }
                Ok(_) => debug!("No chapters found for '{}'", name),
                Err(e) => warn!("Chapter extraction failed for '{}': {e}", name),
            }
        }
    }

    Ok(())
}

// ── 辅助函数 ──────────────────────────────────────────────────────────

async fn materialize_people(
    pool: &PgPool,
    item_id: Uuid,
    metadata: &MetadataResult,
    sources: &[&ScrapeSource<'_>],
    cache_dir: &Path,
    language: &str,
    proxy_url: Option<&str>,
) {
    let tmdb_source = sources
        .iter()
        .copied()
        .find(|source| source.name == "TheMovieDb" && source.provider.supports(MediaType::Person));

    let mut unique_people = HashMap::new();
    for person in metadata
        .actors
        .iter()
        .chain(metadata.directors.iter())
        .chain(metadata.writers.iter())
    {
        if person.name.trim().is_empty() {
            continue;
        }
        let Some(identity_key) = person_id(person) else {
            continue;
        };
        unique_people
            .entry(identity_key)
            .or_insert_with(|| person.clone());
    }

    let stubs = unique_people
        .iter()
        .filter_map(|(identity_key, person)| {
            let provider_ids = serde_json::to_value(&person.provider_ids)
                .map_err(|error| {
                    warn!(%error, person = %person.name, "Cannot serialize person provider IDs");
                })
                .ok()?;
            Some(PersonStub {
                identity_key: identity_key.clone(),
                name: person.name.clone(),
                provider_ids,
                image_url: person.image_url.clone(),
            })
        })
        .collect::<Vec<_>>();
    let rows = match upsert_stubs(pool, &stubs).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(%error, "Cannot persist person stubs");
            return;
        }
    };
    if let Err(error) = emby_db::repo::people::cache_item_person_projection(&pool, item_id).await {
        warn!(%error, "Cannot update person wire-ID cache");
    }
    let row_ids = rows
        .into_iter()
        .map(|row| (row.identity_key, row.id))
        .collect::<HashMap<_, _>>();
    let refresh_candidates = if tmdb_source.is_some() {
        unique_people
            .iter()
            .filter(|(_, person)| person.provider_ids.contains_key("Tmdb"))
            .map(|(identity_key, _)| identity_key.clone())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let claimed = match claim_metadata_refreshes(pool, &refresh_candidates).await {
        Ok(claimed) => claimed.into_iter().collect::<HashSet<_>>(),
        Err(error) => {
            warn!(%error, "Cannot reserve person metadata refreshes");
            HashSet::new()
        }
    };
    let pending = unique_people
        .into_iter()
        .filter_map(|(identity_key, person)| {
            claimed
                .contains(&identity_key)
                .then(|| row_ids.get(&identity_key).copied())
                .flatten()
                .map(|row_id| (identity_key, person, row_id))
        })
        .collect::<Vec<_>>();

    if pending.is_empty() {
        return;
    }
    let client = match build_http_client(proxy_url) {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "Cannot build HTTP client for person metadata");
            return;
        }
    };
    let pool = pool.clone();
    let cache_dir = cache_dir.to_path_buf();
    stream::iter(pending)
        .for_each_concurrent(3, |(identity_key, credit, _person_id)| {
            let pool = pool.clone();
            let cache_dir = cache_dir.clone();
            let client = client.clone();
            async move {
                let Some(tmdb_id) = credit.provider_ids.get("Tmdb") else {
                    return;
                };
                let Some(tmdb_source) = tmdb_source else {
                    return;
                };
                let detail = match tmdb_source
                    .provider
                    .get_metadata(tmdb_id, MediaType::Person, Some(language))
                    .await
                {
                    Ok(detail) => detail,
                    Err(error) => {
                        warn!(%error, person = %credit.name, "Person metadata lookup failed");
                        return;
                    }
                };
                let image_url = detail
                    .primary_image_url
                    .clone()
                    .or(credit.image_url.clone());
                let image = match image_url.as_deref() {
                    Some(url) => match download_image(&client, url, &cache_dir).await {
                        Ok(stored) => (
                            Some(stored.path.to_string_lossy().to_string()),
                            Some(stored.tag),
                        ),
                        Err(error) => {
                            warn!(%error, person = %credit.name, "Person image download failed");
                            (None, None)
                        }
                    },
                    None => (None, None),
                };
                let provider_ids = serde_json::to_value(&detail.provider_ids)
                    .unwrap_or_else(|_| serde_json::json!({}));
                let external_urls = person_external_urls(&detail.provider_ids);
                let premiere_date = parse_metadata_date(detail.premiere_date.as_deref());
                let production_locations = serde_json::json!(detail.production_locations);
                if let Err(error) = complete_metadata_refresh(
                    &pool,
                    &identity_key,
                    detail.title.as_deref().unwrap_or(&credit.name),
                    detail.overview.as_deref(),
                    &provider_ids,
                    &external_urls,
                    premiere_date,
                    &production_locations,
                    image_url.as_deref(),
                    image.0.as_deref(),
                    image.1.as_deref(),
                )
                .await
                {
                    warn!(%error, person = %credit.name, "Cannot store person metadata");
                }
            }
        })
        .await;
    if let Err(error) = emby_db::repo::people::cache_item_person_projection(&pool, item_id).await {
        warn!(%error, "Cannot refresh person image projection");
    }
}

fn person_external_urls(provider_ids: &HashMap<String, String>) -> serde_json::Value {
    let mut urls = Vec::new();
    if let Some(imdb) = provider_id(provider_ids, "Imdb") {
        push_external_url(
            &mut urls,
            "IMDb",
            format!("https://www.imdb.com/name/{imdb}"),
        );
    }
    if let Some(tmdb) = provider_id(provider_ids, "Tmdb") {
        push_external_url(
            &mut urls,
            "TheMovieDb",
            format!("https://www.themoviedb.org/person/{tmdb}"),
        );
    }
    if let Some(url) = provider_id(provider_ids, "Official Website") {
        push_external_url(&mut urls, "Official Website", url.to_string());
    }
    serde_json::to_value(urls).unwrap_or_else(|_| serde_json::json!([]))
}

fn order_sources<'a>(
    providers: &'a [ScrapeSource<'a>],
    fetcher_order: &[String],
    use_default_when_empty: bool,
) -> Vec<&'a ScrapeSource<'a>> {
    if fetcher_order.is_empty() && use_default_when_empty {
        return providers.iter().collect();
    }

    fetcher_order
        .iter()
        .filter_map(|fetcher_name| {
            providers
                .iter()
                .find(|p| source_name_matches(p.name, fetcher_name))
        })
        .collect()
}

fn metadata_result_priority(
    options: &ScrapeOptions,
    source_index: usize,
    fallback_priority: u32,
) -> u32 {
    options
        .metadata_fetchers_configured
        .then_some(source_index as u32 + 1)
        .unwrap_or(fallback_priority)
}

async fn persist_series_episode_catalog(
    pool: &PgPool,
    series_id: Uuid,
    sources: &[&ScrapeSource<'_>],
    merged: &MetadataResult,
    language: &str,
) -> anyhow::Result<()> {
    for source in sources {
        let provider_id_key = match source.name {
            "TheMovieDb" => "Tmdb",
            "TheTvDb" => "Tvdb",
            _ => continue,
        };
        let Some(external_id) = merged
            .provider_ids
            .get(provider_id_key)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };

        match source
            .provider
            .get_episode_catalog(external_id, Some(language))
            .await
        {
            Ok(entries) => {
                let entries = entries
                    .into_iter()
                    .map(remote_episode_catalog_entry)
                    .collect::<Vec<_>>();
                replace_series_catalog(pool, series_id, source.name, &entries).await?;
                info!(
                    "Stored {} remote episode catalogue entries for series {} from {}",
                    entries.len(),
                    series_id,
                    source.name
                );
                return Ok(());
            }
            Err(error) => warn!(
                "{} episode catalogue lookup failed for series {} (id={}): {error}",
                source.name, series_id, external_id
            ),
        }
    }
    Ok(())
}

fn remote_episode_catalog_entry(entry: EpisodeCatalogEntry) -> RemoteEpisodeCatalogEntry {
    RemoteEpisodeCatalogEntry {
        season_number: entry.season_number,
        episode_number: entry.episode_number,
        name: entry.name,
        overview: entry.overview,
        premiere_date: parse_metadata_date(entry.premiere_date.as_deref()),
        production_year: entry.production_year,
    }
}

fn source_name_matches(provider_name: &str, configured_name: &str) -> bool {
    provider_name.eq_ignore_ascii_case(configured_name)
        || provider_name == "TheMovieDb" && configured_name.eq_ignore_ascii_case("TheMovieDb")
        || provider_name == "TheTvDb"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "thetvdb" | "the tvdb"
            )
        || provider_name == "FanArt"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "fanart" | "fanart.tv" | "fanarttv"
            )
}

fn metadata_search_query_hint(
    name: &str,
    year: Option<i32>,
    media_path: Option<&Path>,
) -> (String, Option<i32>) {
    let (name_title, name_year) = clean_title_and_year(name);
    let (path_title, path_year) = media_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(clean_title_and_year)
        .unwrap_or_else(|| (String::new(), None));

    let title = if !name_title.is_empty() {
        name_title
    } else if !path_title.is_empty() {
        path_title
    } else {
        name.trim().to_string()
    };
    (title, year.or(name_year).or(path_year))
}

fn clean_title_and_year(raw: &str) -> (String, Option<i32>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    let mut cut_at = trimmed.len();
    let mut parsed_year = None;
    if let Some((start, _, year)) = last_year_marker(trimmed) {
        if start > 0 {
            cut_at = start;
            parsed_year = Some(year);
        }
    }
    if let Some(episode_at) = episode_marker_start(&trimmed[..cut_at]) {
        cut_at = cut_at.min(episode_at);
    }

    let mut title = trimmed[..cut_at]
        .trim_matches(|c: char| {
            c.is_ascii_whitespace()
                || matches!(
                    c,
                    '.' | '_' | '-' | '(' | ')' | '[' | ']' | '{' | '}' | '：' | ':'
                )
        })
        .to_string();
    if title.contains('_') {
        title = title.replace('_', " ");
    }
    if title.contains('.') && title.split_whitespace().count() <= 1 {
        title = replace_separator_dots(&title);
    }
    (collapse_title_spaces(&title), parsed_year)
}

/// Replace scene-release separator dots with spaces while preserving decimal
/// numbers embedded in titles (for example `0.5的男人`, `2.0`, or `99.9`),
/// without mistaking release boundaries such as `2023.1080p` or `1917.2019`.
fn replace_separator_dots(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    for (idx, ch) in value.char_indices() {
        if ch == '.' && !is_embedded_decimal_dot(bytes, idx) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_embedded_decimal_dot(bytes: &[u8], dot_idx: usize) -> bool {
    let mut left = dot_idx;
    while left > 0 && bytes[left - 1].is_ascii_digit() {
        left -= 1;
    }
    let digits_before = dot_idx - left;
    if !(1..=2).contains(&digits_before) {
        return false;
    }

    let mut right = dot_idx + 1;
    while right < bytes.len() && bytes[right].is_ascii_digit() {
        right += 1;
    }
    let digits_after = right - (dot_idx + 1);
    if !(1..=2).contains(&digits_after) {
        return false;
    }

    !bytes.get(right).is_some_and(u8::is_ascii_alphabetic)
}

fn collapse_title_spaces(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

fn last_year_marker(value: &str) -> Option<(usize, usize, i32)> {
    let bytes = value.as_bytes();
    let mut found = None;
    for start in 0..bytes.len().saturating_sub(3) {
        if !bytes[start..start + 4]
            .iter()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        let year_text = &value[start..start + 4];
        let Ok(year) = year_text.parse::<i32>() else {
            continue;
        };
        if !(1900..=2099).contains(&year) {
            continue;
        }
        let end = start + 4;
        if is_year_boundary(bytes.get(start.wrapping_sub(1)).copied(), start == 0)
            && is_year_boundary(bytes.get(end).copied(), end >= bytes.len())
        {
            found = Some((start, end, year));
        }
    }
    found
}

fn is_year_boundary(byte: Option<u8>, is_edge: bool) -> bool {
    if is_edge {
        return true;
    }
    matches!(
        byte,
        Some(b' ' | b'\t' | b'.' | b'_' | b'-' | b'(' | b')' | b'[' | b']' | b'{' | b'}')
    )
}

fn episode_marker_start(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    for start in 0..bytes.len().saturating_sub(4) {
        let marker = &bytes[start..start + 5];
        let looks_like_marker = matches!(marker[0], b's' | b'S')
            && marker[1].is_ascii_digit()
            && marker[2].is_ascii_digit()
            && matches!(marker[3], b'e' | b'E')
            && marker[4].is_ascii_digit();
        if !looks_like_marker {
            continue;
        }
        let before_ok = start == 0
            || matches!(
                bytes.get(start - 1).copied(),
                Some(b' ' | b'.' | b'_' | b'-' | b'(' | b'[')
            );
        if before_ok {
            return Some(start);
        }
    }
    None
}

/// 把 NfoMetadata 转换为 MetadataResult（priority=0，最高优先级）
fn nfo_to_metadata_result(nfo: emby_scanner::nfo::NfoMetadata) -> MetadataResult {
    let actors: Vec<PersonInfo> = nfo
        .actors
        .iter()
        .map(|a| PersonInfo {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
            image_url: a.thumb.clone(),
            provider_ids: HashMap::new(),
        })
        .collect();

    let directors: Vec<PersonInfo> = nfo
        .directors
        .iter()
        .map(|d| PersonInfo {
            name: d.clone(),
            role: Some("Director".into()),
            ..Default::default()
        })
        .collect();

    let writers: Vec<PersonInfo> = nfo
        .writers
        .iter()
        .map(|w| PersonInfo {
            name: w.clone(),
            role: Some("Writer".into()),
            ..Default::default()
        })
        .collect();

    MetadataResult {
        provider_name: "Nfo".into(),
        priority: 0,
        title: nfo.title.or(nfo.episode_title),
        original_title: nfo.original_title,
        sort_title: nfo.sort_title,
        overview: nfo.plot,
        tagline: nfo.tagline,
        year: nfo.year,
        premiere_date: nfo.premiered.or(nfo.aired),
        status: nfo.status,
        runtime_minutes: nfo.runtime,
        community_rating: nfo.rating,
        official_rating: nfo.mpaa,
        genres: nfo.genres,
        tags: nfo.tags,
        studios: nfo.studios,
        directors,
        writers,
        actors,
        provider_ids: nfo.provider_ids,
        season_number: nfo.season,
        episode_number: nfo.episode,
        ..Default::default()
    }
}

fn parse_metadata_date(value: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    value
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap())
        .map(|dt| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc))
}

fn normalize_series_status(status: &str) -> String {
    match status.trim().to_ascii_lowercase().as_str() {
        "returning series" | "continuing" | "in production" | "planned" => "Continuing".into(),
        "ended" | "canceled" | "cancelled" => "Ended".into(),
        other if other.is_empty() => String::new(),
        _ => status.trim().to_string(),
    }
}

fn metadata_extra_data(meta: &MetadataResult) -> Option<serde_json::Value> {
    let mut object = serde_json::Map::new();
    if let Some(status) = meta
        .status
        .as_deref()
        .map(normalize_series_status)
        .filter(|status| !status.is_empty())
    {
        object.insert("Status".into(), serde_json::Value::String(status));
    }
    if !meta.production_locations.is_empty() {
        object.insert(
            "ProductionLocations".into(),
            serde_json::json!(meta.production_locations),
        );
    }
    (!object.is_empty()).then_some(serde_json::Value::Object(object))
}

fn provider_id<'a>(provider_ids: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    provider_ids
        .iter()
        .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
        .map(|(_, value)| value.as_str())
}

fn push_external_url(urls: &mut Vec<serde_json::Value>, name: &str, url: String) {
    urls.push(serde_json::json!({
        "Name": name,
        "Url": url,
    }));
}

fn tmdb_external_url(
    meta: &MetadataResult,
    media_type: MediaType,
    tmdb_id: &str,
) -> Option<String> {
    match media_type {
        MediaType::Movie => Some(format!("https://www.themoviedb.org/movie/{tmdb_id}")),
        MediaType::Series => Some(format!("https://www.themoviedb.org/tv/{tmdb_id}")),
        MediaType::Season => provider_id(&meta.provider_ids, "TmdbSeries").map(|series_id| {
            let season = meta.season_number.unwrap_or(0);
            format!("https://www.themoviedb.org/tv/{series_id}/season/{season}")
        }),
        MediaType::Episode => provider_id(&meta.provider_ids, "TmdbSeries").map(|series_id| {
            let season = meta.season_number.unwrap_or(0);
            let episode = meta.episode_number.unwrap_or(0);
            format!("https://www.themoviedb.org/tv/{series_id}/season/{season}/episode/{episode}")
        }),
        MediaType::Person => None,
    }
}

fn build_external_urls(meta: &MetadataResult, media_type: MediaType) -> serde_json::Value {
    let mut urls = Vec::new();

    if let Some(douban) = provider_id(&meta.provider_ids, "Douban") {
        push_external_url(
            &mut urls,
            "Douban",
            format!("https://movie.douban.com/subject/{douban}/"),
        );
    }
    if let Some(imdb) = provider_id(&meta.provider_ids, "Imdb") {
        push_external_url(
            &mut urls,
            "IMDb",
            format!("https://www.imdb.com/title/{imdb}"),
        );
    }
    if let Some(tmdb) = provider_id(&meta.provider_ids, "Tmdb") {
        if let Some(url) = tmdb_external_url(meta, media_type, tmdb) {
            push_external_url(&mut urls, "TheMovieDb", url);
        }
    }
    if let Some(tvdb) = provider_id(&meta.provider_ids, "Tvdb") {
        let tab = match media_type {
            MediaType::Movie => "movie",
            _ => "series",
        };
        push_external_url(
            &mut urls,
            "TheTVDB",
            format!("https://thetvdb.com/?tab={tab}&id={tvdb}"),
        );
    }
    if let Some(tmdb) = provider_id(&meta.provider_ids, "Tmdb") {
        let id_type = match media_type {
            MediaType::Movie => "movie",
            MediaType::Series | MediaType::Season | MediaType::Episode => "show",
            MediaType::Person => "person",
        };
        push_external_url(
            &mut urls,
            "Trakt",
            format!("https://trakt.tv/search/tmdb/{tmdb}?id_type={id_type}"),
        );
    }

    serde_json::Value::Array(urls)
}

/// 从合并后的 MetadataResult 构建 NfoWriteData
fn build_nfo_data(
    meta: &MetadataResult,
    item_type: &str,
    _people_arr: &[serde_json::Value],
) -> NfoWriteData {
    let actors: Vec<NfoWriteActor> = meta
        .actors
        .iter()
        .map(|a| NfoWriteActor {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
        })
        .collect();

    NfoWriteData {
        item_type: match item_type {
            "Series" => "tvshow".into(),
            "Episode" => "episodedetails".into(),
            _ => "movie".into(),
        },
        title: meta.title.clone(),
        original_title: meta.original_title.clone(),
        sort_title: meta.sort_title.clone(),
        year: meta.year,
        plot: meta.overview.clone(),
        tagline: meta.tagline.clone(),
        rating: meta.community_rating,
        mpaa: meta.official_rating.clone(),
        runtime: meta.runtime_minutes,
        genres: meta.genres.clone(),
        tags: meta.tags.clone(),
        studios: meta.studios.clone(),
        directors: meta.directors.iter().map(|d| d.name.clone()).collect(),
        writers: meta.writers.iter().map(|w| w.name.clone()).collect(),
        actors,
        premiered: meta.premiere_date.clone(),
        status: meta.status.clone(),
        tmdb_id: meta.provider_ids.get("Tmdb").cloned(),
        imdb_id: meta.provider_ids.get("Imdb").cloned(),
        tvdb_id: meta.provider_ids.get("Tvdb").cloned(),
        season: meta.season_number,
        episode: meta.episode_number,
    }
}

/// 构建带代理的 HTTP client（用于图片下载）
fn build_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    shared_http_client(proxy_url, std::time::Duration::from_secs(60))
        .map_err(|error| anyhow::anyhow!("Build HTTP client failed: {error}"))
}

fn person_id(person: &PersonInfo) -> Option<String> {
    provider_id(&person.provider_ids, "Tmdb")
        .map(|id| format!("tmdb-person-{id}"))
        .or_else(|| {
            provider_id(&person.provider_ids, "TvdbPerson").map(|id| format!("tvdb-person-{id}"))
        })
        .or_else(|| {
            Some(format!(
                "person-{}",
                stable_tag(&person.name.trim().to_lowercase())
            ))
        })
}

fn stable_tag(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

async fn apply_local_images(
    pool: &PgPool,
    item_id: Uuid,
    media_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    image_tags: &mut HashMap<String, String>,
    backdrop_tags: &mut Vec<String>,
) {
    if local_image_paths.is_empty() {
        return;
    }
    let entity_id = match entity_id_for_version(pool, item_id).await {
        Ok(Some(entity_id)) => entity_id,
        Ok(None) => {
            warn!(%item_id, "Cannot attach local images to a missing media version");
            return;
        }
        Err(error) => {
            warn!(%error, %item_id, "Cannot resolve local image owner");
            return;
        }
    };
    for path in local_image_paths {
        let Some(image_type) = local_image_type(media_path, path) else {
            continue;
        };
        let tag = compute_tag(path).await;
        if image_type == "Backdrop" {
            if backdrop_tags.is_empty() {
                match upsert_image(pool, entity_id, image_type, 0, path, &tag, None, None).await {
                    Ok(()) => backdrop_tags.push(tag),
                    Err(error) => {
                        warn!("Failed to store local backdrop for item {item_id}: {error}")
                    }
                }
            }
        } else if !image_tags.contains_key(image_type) {
            match upsert_image(pool, entity_id, image_type, 0, path, &tag, None, None).await {
                Ok(()) => {
                    image_tags.insert(image_type.to_string(), tag);
                }
                Err(error) => {
                    warn!("Failed to store local {image_type} image for item {item_id}: {error}")
                }
            }
        }
    }
}

fn local_image_type(media_path: Option<&Path>, image_path: &Path) -> Option<&'static str> {
    let stem = image_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let media_stem = media_path
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    if media_stem.as_deref() == Some(stem.as_str()) {
        return Some("Primary");
    }

    if let Some(media_stem) = media_stem
        && let Some(suffix) = stem.strip_prefix(&media_stem)
        && let Some(suffix) = suffix.strip_prefix(['-', '.'])
    {
        return named_image_type(suffix);
    }
    named_image_type(&stem)
}

fn named_image_type(stem: &str) -> Option<&'static str> {
    let base = stem
        .trim_end_matches(|character: char| character.is_ascii_digit())
        .trim_end_matches(['-', '_', '.']);
    match base {
        "poster" | "folder" | "cover" | "tvshow" | "season" => Some("Primary"),
        "fanart" | "backdrop" | "background" => Some("Backdrop"),
        "logo" | "clearlogo" => Some("Logo"),
        "thumb" | "thumbnail" => Some("Thumb"),
        "banner" => Some("Banner"),
        _ => None,
    }
}

async fn image_external_id(
    pool: &PgPool,
    item_id: Uuid,
    media_type: MediaType,
    provider_name: &str,
    merged: &MetadataResult,
) -> anyhow::Result<Option<String>> {
    let id = match provider_name {
        "TheMovieDb" => match media_type {
            MediaType::Season | MediaType::Episode => {
                tmdb_hierarchy_provider_key(pool, item_id, media_type).await?
            }
            _ => merged.provider_ids.get("Tmdb").cloned(),
        },
        "TheTvDb" => match media_type {
            MediaType::Movie => merged.provider_ids.get("Tvdb").cloned(),
            MediaType::Season | MediaType::Episode => {
                if let Some(id) = merged.provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else {
                    tvdb_hierarchy_provider_key(pool, item_id, media_type).await?
                }
            }
            MediaType::Series => {
                if let Some(id) = merged.provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else {
                    tvdb_hierarchy_provider_key(pool, item_id, media_type).await?
                }
            }
            MediaType::Person => None,
        },
        "FanArt" | "Fanart" | "fanart.tv" => match media_type {
            MediaType::Movie => merged.provider_ids.get("Tmdb").cloned(),
            MediaType::Series => {
                if let Some(id) = merged.provider_ids.get("Tvdb").cloned() {
                    Some(id)
                } else {
                    tvdb_hierarchy_provider_key(pool, item_id, media_type).await?
                }
            }
            MediaType::Season | MediaType::Episode => {
                tvdb_hierarchy_provider_key(pool, item_id, media_type)
                    .await?
                    .or_else(|| merged.provider_ids.get("Tvdb").cloned())
            }
            MediaType::Person => None,
        },
        _ => None,
    };
    Ok(id)
}

fn image_requirements_satisfied(
    image_tags: &HashMap<String, String>,
    backdrop_tags: &[String],
) -> bool {
    ["Primary", "Logo", "Thumb", "Banner"]
        .iter()
        .all(|image_type| image_tags.contains_key(*image_type))
        && !backdrop_tags.is_empty()
}

async fn existing_image_tags(
    pool: &PgPool,
    item_id: Uuid,
) -> anyhow::Result<(HashMap<String, String>, Vec<String>)> {
    let Some(entity_id) =
        sqlx::query_scalar::<_, Uuid>("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(item_id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok((HashMap::new(), Vec::new()));
    };
    emby_db::repo::images::prune_missing_files_for_entity(pool, entity_id).await?;

    let values = sqlx::query_as::<_, (serde_json::Value, serde_json::Value)>(
        "SELECT image_tags, backdrop_image_tags FROM media_entities WHERE id = $1",
    )
    .bind(entity_id)
    .fetch_optional(pool)
    .await?;
    let Some((image_tags, backdrop_tags)) = values else {
        return Ok((HashMap::new(), Vec::new()));
    };
    Ok((
        serde_json::from_value(image_tags).unwrap_or_default(),
        serde_json::from_value(backdrop_tags).unwrap_or_default(),
    ))
}

fn tmdb_id_matches_media_type(id: &str, media_type: MediaType) -> bool {
    match media_type {
        MediaType::Season => id.split(':').count() == 2,
        MediaType::Episode => id.split(':').count() == 3,
        _ => !id.contains(':'),
    }
}

fn best_remote_image<'a>(
    images: &'a [RemoteImageResult],
    image_type: &str,
    language: &str,
) -> Option<&'a RemoteImageResult> {
    images
        .iter()
        .filter(|img| img.image_type.eq_ignore_ascii_case(image_type))
        .max_by(|a, b| {
            remote_image_score(a, language)
                .partial_cmp(&remote_image_score(b, language))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

fn remote_image_score(image: &RemoteImageResult, language: &str) -> f64 {
    let mut score = image.rating.unwrap_or(0.0);
    let preferred = language.to_ascii_lowercase();
    let preferred_base = preferred.split('-').next().unwrap_or(&preferred);
    match image.language.as_deref().map(str::to_ascii_lowercase) {
        Some(lang) if lang == preferred || lang == preferred_base => score += 1000.0,
        Some(lang) if lang == "en" => score += 50.0,
        None => score += 100.0,
        _ => {}
    }
    score
}

async fn item_provider_ids(
    pool: &PgPool,
    item_id: Uuid,
) -> anyhow::Result<HashMap<String, String>> {
    let value = sqlx::query_scalar::<_, serde_json::Value>(
        r#"SELECT entity.provider_ids
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?
    .unwrap_or(serde_json::json!({}));
    serde_json::from_value(value).map_err(|error| anyhow::anyhow!("Invalid provider IDs: {error}"))
}

async fn tmdb_hierarchy_provider_key(
    pool: &PgPool,
    item_id: Uuid,
    media_type: MediaType,
) -> anyhow::Result<Option<String>> {
    match media_type {
        MediaType::Season => {
            let row: Option<(Option<i32>, serde_json::Value)> = sqlx::query_as(
                r#"SELECT season_entity.index_number, series_entity.provider_ids
                   FROM media_versions season_version
                   JOIN media_entities season_entity ON season_entity.id = season_version.entity_id
                   JOIN media_versions series_version ON series_version.id = season_entity.series_id
                   JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
                   WHERE season_version.id = $1"#,
            )
            .bind(item_id)
            .fetch_optional(pool)
            .await?;
            let Some((Some(season_number), provider_ids)) = row else {
                return Ok(None);
            };
            let ids: HashMap<String, String> = serde_json::from_value(provider_ids)
                .map_err(|error| anyhow::anyhow!("Invalid provider IDs: {error}"))?;
            Ok(ids
                .get("Tmdb")
                .map(|series_tmdb| format!("{series_tmdb}:{season_number}")))
        }
        MediaType::Episode => {
            let row: Option<(Option<i32>, Option<i32>, serde_json::Value)> = sqlx::query_as(
                r#"SELECT episode_entity.parent_index_number, episode_entity.index_number, series_entity.provider_ids
                   FROM media_versions episode_version
                   JOIN media_entities episode_entity ON episode_entity.id = episode_version.entity_id
                   JOIN media_versions series_version ON series_version.id = episode_entity.series_id
                   JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
                   WHERE episode_version.id = $1"#,
            )
            .bind(item_id)
            .fetch_optional(pool)
            .await?;
            let Some((Some(season_number), Some(episode_number), provider_ids)) = row else {
                return Ok(None);
            };
            let ids: HashMap<String, String> = serde_json::from_value(provider_ids)
                .map_err(|error| anyhow::anyhow!("Invalid provider IDs: {error}"))?;
            Ok(ids
                .get("Tmdb")
                .map(|series_tmdb| format!("{series_tmdb}:{season_number}:{episode_number}")))
        }
        _ => Ok(None),
    }
}

async fn tvdb_hierarchy_provider_key(
    pool: &PgPool,
    item_id: Uuid,
    media_type: MediaType,
) -> anyhow::Result<Option<String>> {
    let hierarchy = match media_type {
        MediaType::Series => {
            let provider_ids = sqlx::query_scalar::<_, serde_json::Value>(
                r#"SELECT entity.provider_ids
                   FROM media_versions version
                   JOIN media_entities entity ON entity.id = version.entity_id
                   WHERE version.id = $1"#,
            )
            .bind(item_id)
            .fetch_optional(pool)
            .await?;
            provider_ids.map(|provider_ids| (provider_ids, None, None))
        }
        MediaType::Season => sqlx::query_as::<_, (serde_json::Value, Option<i32>)>(
            r#"SELECT series_entity.provider_ids, item_entity.index_number
                   FROM media_versions item_version
                   JOIN media_entities item_entity ON item_entity.id = item_version.entity_id
                   JOIN media_versions series_version ON series_version.id = item_entity.series_id
                   JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
                   WHERE item_version.id = $1"#,
        )
        .bind(item_id)
        .fetch_optional(pool)
        .await?
        .map(|(provider_ids, season)| (provider_ids, season, None)),
        MediaType::Episode => {
            sqlx::query_as::<_, (serde_json::Value, Option<i32>, Option<i32>)>(
                r#"SELECT series_entity.provider_ids, item_entity.parent_index_number, item_entity.index_number
                   FROM media_versions item_version
                   JOIN media_entities item_entity ON item_entity.id = item_version.entity_id
                   JOIN media_versions series_version ON series_version.id = item_entity.series_id
                   JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
                   WHERE item_version.id = $1"#,
            )
            .bind(item_id)
            .fetch_optional(pool)
            .await?
        }
        _ => None,
    };
    let Some((provider_ids, season_number, episode_number)) = hierarchy else {
        return Ok(None);
    };
    let ids: HashMap<String, String> = serde_json::from_value(provider_ids)
        .map_err(|error| anyhow::anyhow!("Invalid provider IDs: {error}"))?;
    let Some(series_id) = ids.get("Tvdb") else {
        return Ok(None);
    };
    Ok(match media_type {
        MediaType::Series => Some(series_id.clone()),
        MediaType::Season => season_number.map(|season| format!("{series_id}:{season}")),
        MediaType::Episode => season_number
            .zip(episode_number)
            .map(|(season, episode)| format!("{series_id}:{season}:{episode}")),
        _ => None,
    })
}

async fn propagate_series_metadata(
    pool: &PgPool,
    series_id: Uuid,
    series_name: &str,
    image_tags: &serde_json::Value,
    backdrop_tags: &serde_json::Value,
) -> sqlx::Result<()> {
    let primary_tag = image_tags
        .get("Primary")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let thumb_tag = series_thumb_tag(image_tags);
    let logo_tag = image_tags
        .get("Logo")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let backdrop_tags: Vec<String> =
        serde_json::from_value(backdrop_tags.clone()).unwrap_or_default();
    let mut propagated = serde_json::Map::new();
    propagated.insert("SeriesName".into(), serde_json::json!(series_name));
    if let Some(primary_tag) = primary_tag {
        propagated.insert(
            "SeriesPrimaryImageItemId".into(),
            serde_json::json!(series_id),
        );
        propagated.insert(
            "SeriesPrimaryImageTag".into(),
            serde_json::json!(&primary_tag),
        );
        propagated.insert(
            "ParentPrimaryImageItemId".into(),
            serde_json::json!(series_id),
        );
        propagated.insert(
            "ParentPrimaryImageTag".into(),
            serde_json::json!(primary_tag),
        );
    }
    if let Some(thumb_tag) = thumb_tag {
        propagated.insert("ParentThumbItemId".into(), serde_json::json!(series_id));
        propagated.insert("ParentThumbImageTag".into(), serde_json::json!(thumb_tag));
    }
    if let Some(logo_tag) = logo_tag {
        propagated.insert("ParentLogoItemId".into(), serde_json::json!(series_id));
        propagated.insert("ParentLogoImageTag".into(), serde_json::json!(logo_tag));
    }
    if !backdrop_tags.is_empty() {
        propagated.insert("ParentBackdropItemId".into(), serde_json::json!(series_id));
        propagated.insert(
            "ParentBackdropImageTags".into(),
            serde_json::json!(backdrop_tags),
        );
    }
    let managed_keys = vec![
        "SeriesName",
        "SeriesPrimaryImageItemId",
        "SeriesPrimaryImageTag",
        "ParentPrimaryImageItemId",
        "ParentPrimaryImageTag",
        "ParentThumbItemId",
        "ParentThumbImageTag",
        "ParentLogoItemId",
        "ParentLogoImageTag",
        "ParentBackdropItemId",
        "ParentBackdropImageTags",
    ];
    let propagated = serde_json::Value::Object(propagated);

    sqlx::query(
        r#"UPDATE media_entities
           SET extra_data = (
                   CASE
                       WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                       THEN COALESCE(extra_data, '{}'::jsonb)
                       ELSE '{}'::jsonb
                   END - $2::text[]
               ) || $3::jsonb,
               date_modified = NOW()
           WHERE series_id = $1
             AND extra_data IS DISTINCT FROM ((
                       CASE
                           WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                           THEN COALESCE(extra_data, '{}'::jsonb)
                           ELSE '{}'::jsonb
                       END - $2::text[]
                   ) || $3::jsonb)"#,
    )
    .bind(series_id)
    .bind(managed_keys)
    .bind(propagated)
    .execute(pool)
    .await?;
    Ok(())
}

fn series_thumb_tag(image_tags: &serde_json::Value) -> Option<String> {
    image_tags
        .get("Thumb")
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

async fn propagate_season_name(
    pool: &PgPool,
    season_id: Uuid,
    season_name: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        r#"UPDATE media_entities entity
           SET extra_data = jsonb_set(
                       CASE
                           WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                           THEN COALESCE(extra_data, '{}'::jsonb)
                           ELSE '{}'::jsonb
                       END,
                       '{SeasonName}',
                       to_jsonb($2::text),
                       true
                   ),
                   date_modified = NOW()
           WHERE (entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)
                  OR entity.season_id = $1)
             AND (
                   (CASE
                        WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                        THEN COALESCE(extra_data, '{}'::jsonb)
                        ELSE '{}'::jsonb
                    END) ->> 'SeasonName'
               ) IS DISTINCT FROM $2"#,
    )
    .bind(season_id)
    .bind(season_name)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use async_trait::async_trait;
    use emby_core::error::AppResult;

    use super::{
        ScrapeOptions, ScrapeSource, clean_title_and_year, image_requirements_satisfied,
        local_image_type, metadata_result_priority, order_sources, person_id, series_thumb_tag,
    };
    use crate::provider::{
        MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
        PersonInfo, RemoteImageResult,
    };
    use serde_json::json;

    struct TestProvider(&'static str);

    #[async_trait]
    impl MetadataProvider for TestProvider {
        fn name(&self) -> &str {
            self.0
        }

        fn priority(&self) -> u32 {
            0
        }

        fn supports(&self, _media_type: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            _query: &MetadataSearchQuery,
        ) -> AppResult<Vec<MetadataSearchResult>> {
            Ok(Vec::new())
        }

        async fn get_metadata(
            &self,
            _external_id: &str,
            _media_type: MediaType,
            _language: Option<&str>,
        ) -> AppResult<MetadataResult> {
            Ok(MetadataResult::default())
        }

        async fn get_images(
            &self,
            _external_id: &str,
            _media_type: MediaType,
        ) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn cleans_series_title_with_parenthesized_year() {
        assert_eq!(
            clean_title_and_year("DOTA Dragon's Blood (2021)"),
            ("DOTA Dragon's Blood".to_string(), Some(2021))
        );
    }

    #[test]
    fn cleans_movie_filename_with_quality_suffix() {
        assert_eq!(
            clean_title_and_year(
                "The Super Mario Galaxy Movie (2026) - 1080p.SDR.H.264.24fps.AC3 2.0"
            ),
            ("The Super Mario Galaxy Movie".to_string(), Some(2026))
        );
    }

    #[test]
    fn cleans_episode_filename_to_series_title() {
        assert_eq!(
            clean_title_and_year(
                "DOTA： Dragon's Blood.2021.S01E02.1080p.WEB-DL.DV.HDR.H.264.24fps-PALEALE"
            ),
            ("DOTA： Dragon's Blood".to_string(), Some(2021))
        );
    }

    #[test]
    fn cleans_title_preserving_embedded_decimal_numbers() {
        assert_eq!(
            clean_title_and_year("0.5的男人 (2023)"),
            ("0.5的男人".to_string(), Some(2023))
        );
        assert_eq!(
            clean_title_and_year("0.5的男人.S01E01.1080p"),
            ("0.5的男人".to_string(), None)
        );
        assert_eq!(
            clean_title_and_year("The.Matrix.1999.1080p"),
            ("The Matrix".to_string(), Some(1999))
        );
    }

    #[test]
    fn series_thumb_requires_a_real_thumb_image() {
        assert_eq!(series_thumb_tag(&json!({ "Primary": "poster-tag" })), None);
        assert_eq!(
            series_thumb_tag(&json!({ "Primary": "poster-tag", "Thumb": "thumb-tag" })),
            Some("thumb-tag".into())
        );
    }

    #[test]
    fn classifies_named_and_numbered_local_sidecar_images() {
        let media = Path::new("/media/Movie.mkv");
        assert_eq!(
            local_image_type(Some(media), Path::new("/media/Movie-poster.jpg")),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(Some(media), Path::new("/media/Movie.fanart-2.png")),
            Some("Backdrop")
        );
        assert_eq!(
            local_image_type(Some(media), Path::new("/media/logo.png")),
            Some("Logo")
        );
        assert_eq!(
            local_image_type(Some(media), Path::new("/media/Movie-trailer.jpg")),
            None
        );
    }

    #[test]
    fn remote_image_fetch_stops_only_after_every_supported_type_is_filled() {
        let tags = HashMap::from([
            ("Primary".into(), "primary".into()),
            ("Logo".into(), "logo".into()),
            ("Thumb".into(), "thumb".into()),
            ("Banner".into(), "banner".into()),
        ]);
        assert!(!image_requirements_satisfied(&tags, &[]));
        assert!(image_requirements_satisfied(&tags, &["backdrop".into()]));
    }

    #[test]
    fn fallback_person_identity_is_stable_and_case_insensitive() {
        let first = PersonInfo {
            name: " Matt Damon ".into(),
            ..Default::default()
        };
        let second = PersonInfo {
            name: "matt damon".into(),
            ..Default::default()
        };
        assert_eq!(person_id(&first), person_id(&second));
    }

    #[test]
    fn explicit_empty_provider_order_does_not_reenable_all_sources() {
        let tmdb = TestProvider("TheMovieDb");
        let tvdb = TestProvider("TheTvDb");
        let sources = [
            ScrapeSource {
                name: "TheMovieDb",
                priority: 2,
                provider: &tmdb,
            },
            ScrapeSource {
                name: "TheTvDb",
                priority: 3,
                provider: &tvdb,
            },
        ];

        assert!(order_sources(&sources, &[], false).is_empty());
        let defaults = order_sources(&sources, &[], true);
        assert_eq!(defaults.len(), 2);
        assert_eq!(defaults[0].name, "TheMovieDb");
        assert_eq!(defaults[1].name, "TheTvDb");
    }

    #[test]
    fn configured_fetcher_order_controls_metadata_merge_priority() {
        let configured = ScrapeOptions {
            metadata_fetchers_configured: true,
            ..Default::default()
        };
        assert_eq!(metadata_result_priority(&configured, 0, 3), 1);
        assert_eq!(metadata_result_priority(&configured, 1, 2), 2);
        assert_eq!(metadata_result_priority(&ScrapeOptions::default(), 0, 3), 3);
    }
}

/// 计算图片文件的 tag
async fn compute_tag(path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    if let Ok(meta) = tokio::fs::metadata(path).await {
        meta.len().hash(&mut h);
        if let Ok(modified) = meta.modified()
            && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            elapsed.as_nanos().hash(&mut h);
        }
    }
    format!("{:016x}", h.finish())
}

/// 插入或更新 images 表
async fn upsert_image(
    pool: &PgPool,
    entity_id: Uuid,
    image_type: &str,
    image_index: i32,
    path: &Path,
    tag: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<(), sqlx::Error> {
    let path_str = path.to_string_lossy().to_string();
    let size = tokio::fs::metadata(path)
        .await
        .ok()
        .and_then(|metadata| i64::try_from(metadata.len()).ok());
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_lowercase();

    sqlx::query(
        r#"INSERT INTO images (owner_type, owner_id, image_type, image_index, path, tag, width, height, size, format)
           VALUES ('Entity', $1, $2, $3, $4, $5, $6, $7, $8, $9)
           ON CONFLICT (owner_type, owner_id, image_type, image_index)
           DO UPDATE SET path=$4, tag=$5, width=$6, height=$7, size=$8, format=$9"#,
    )
    .bind(entity_id).bind(image_type).bind(image_index)
    .bind(&path_str).bind(tag)
    .bind(width.and_then(|value| i32::try_from(value).ok()))
    .bind(height.and_then(|value| i32::try_from(value).ok()))
    .bind(size).bind(&ext)
    .execute(pool)
    .await?;
    Ok(())
}
