//! 刮削引擎 — 多刮削源、优先级合并、NFO 写入。
//!
//! 调用流程：
//!   1. 读取 TypeOptions 确定刮削源顺序（NFO > TMDB > TVDB，可配置）
//!   2. 如果媒体文件旁有 NFO，优先读取（priority=0）
//!   3. 按优先级顺序调用各 provider 搜索 + 获取元数据
//!   4. 用 merge 引擎合并所有结果（高优先级字段覆盖低优先级）
//!   5. 下载图片（poster / backdrop）
//!   6. 更新数据库
//!   7. 如果 SaveLocalMetadata=true，写入 NFO 文件

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::{AppError, AppResult};

use futures_util::{StreamExt, stream};
use sqlx::PgPool;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::images::{StoredImageBlob, download_image};
use crate::merge::{
    HierarchyLookup, IdentityMatch, TRUSTED_PROVIDERS, compare_identity, insert_provider_id, merge,
    merge_provider_ids,
};
use crate::posterizarr::{AssetIds, PosterizarrFetchResult, PosterizarrImageFetcher};
use crate::provider::{
    EpisodeCatalogEntry, MIN_AUTO_MATCH_SCORE, MediaType, MetadataProvider, MetadataResult,
    MetadataSearchQuery, MetadataSearchResult, PersonInfo, RemoteImageResult, score_search_result,
    shared_http_client, title_search_candidates,
};
use emby_db::models::MediaItemRow;
use emby_db::repo::{
    episode_catalog::{RemoteEpisodeCatalogEntry, replace_series_catalog},
    images::StagedImage,
    items::{
        AttachCanonicalOutcome, MediaItemUpdate, attach_version_to_existing_entity,
        canonical_hierarchy_version_id, entity_id_for_version,
        find_canonical_entity_row_by_provider, find_scraped_episode_by_hierarchy,
        propagate_season_name, propagate_series_name, update_metadata,
    },
    people::{
        PersonMetadataRefresh, PersonStub, PortraitSnapshot, complete_claimed_metadata_refresh,
        upsert_stubs,
    },
    scrape_tracking::{ScrapeResult, finish_scrape_attempt, sanitize_scrape_error},
};
use emby_scanner::nfo::{NfoMetadata, field_locked, parse_file};
use emby_scanner::nfo_writer::{NfoWriteActor, NfoWriteData, nfo_path_for_media_item, write_nfo};
use emby_scanner::provider_ids::{
    clean_release_title, extract_provider_ids_from_path, is_release_year, strip_provider_id_tags,
    x_episode_marker,
};

mod artwork;
mod collections;
mod enrichment;
mod identity;
mod local_artwork;
mod nfo;
mod people;
mod sources;
#[cfg(test)]
mod tests;

pub use artwork::*;
pub use collections::*;
pub use identity::*;
pub use local_artwork::*;
pub use sources::*;

use enrichment::{ActorBatch, ActorEnrichmentQueue};
use nfo::*;
use people::*;

/// Process-wide single-flight lock table preventing redundant concurrent scrapes
/// of the same logical work.
///
/// Strict 2-level DAG order (AB-BA deadlock impossible):
/// - Level 1: `entity:{entity_id}` (acquired once at scrape entry)
/// - Level 2: `provider:{library_id}:{item_type}:{provider}:{external_id}` (at most one per scrape)
pub struct ScrapeSingleFlight(KeyedAsyncLocks<String>);

impl Default for ScrapeSingleFlight {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrapeSingleFlight {
    pub fn new() -> Self {
        Self(KeyedAsyncLocks::with_prune_threshold(1024))
    }

    pub async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.0.lock_for(key.to_string()).lock_owned().await
    }

    #[cfg(test)]
    fn live_entries(&self) -> usize {
        self.0.active_count()
    }
}

static GLOBAL_SCRAPE_SINGLE_FLIGHT: LazyLock<ScrapeSingleFlight> =
    LazyLock::new(ScrapeSingleFlight::new);

/// Structured outcome of a [`scrape_item_full`] attempt so callers (such as
/// manual refreshes, scanners, and catch-up tasks) can distinguish real
/// updates (plus any touched TMDB collection), deduplicated canonical entity
/// reuse, locked skips, and misses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrapeOutcome {
    Updated {
        posterizarr_dispatch_needed: bool,
        tmdb_collection_id: Option<String>,
        tmdb_collection_name: Option<String>,
    },
    ReusedExisting,
    SkippedLocked,
    NoMatch,
}

struct ScrapeSession<'a> {
    pool: &'a PgPool,
    item_id: i64,
    row: &'a MediaItemRow,
    name: &'a str,
    item_type: &'a str,
    media_type: MediaType,
    media_path: Option<&'a Path>,
    local_image_paths: &'a [PathBuf],
    cache_dir: &'a Path,
    lang: &'a str,
    proxy_url: Option<&'a str>,
    options: &'a ScrapeOptions,
    collection_provider: Option<&'a crate::tmdb::TmdbProvider>,
    has_image_providers: bool,
    tvdb_available: bool,
    allow_dedup_reuse: bool,
    // Held until persistence completes, strictly after the entity lock.
    provider_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

pub struct ScrapeRequest<'a> {
    pub item_id: i64,
    pub name: &'a str,
    pub year: Option<i32>,
    pub item_type: &'a str,
    pub sources: &'a [ScrapeSource<'a>],
    pub media_path: Option<&'a Path>,
    pub nfo_path: Option<&'a Path>,
    pub image_paths: &'a [PathBuf],
    pub language: &'a str,
    pub proxy_url: Option<&'a str>,
    pub options: &'a ScrapeOptions,
}

/// Scrape one version, recording the result against the surviving version.
pub async fn scrape_item_full(
    pool: &PgPool,
    cache_dir: &Path,
    request: ScrapeRequest<'_>,
) -> anyhow::Result<ScrapeOutcome> {
    let mut version_id = request.item_id;
    let options = request.options;
    let result = scrape_version(pool, &mut version_id, cache_dir, request).await;
    if !options.local_sidecar_only {
        let error;
        let status = match &result {
            Ok(ScrapeOutcome::Updated { .. } | ScrapeOutcome::ReusedExisting) => ScrapeResult::Ok,
            Ok(ScrapeOutcome::NoMatch) => ScrapeResult::NoMatch,
            Ok(ScrapeOutcome::SkippedLocked) => ScrapeResult::Locked,
            Err(err) => {
                error = err.to_string();
                ScrapeResult::Failed(&error)
            }
        };
        finish_scrape_attempt(pool, version_id, status).await?;
    }
    result
}

async fn scrape_version(
    pool: &PgPool,
    version_id: &mut i64,
    cache_dir: &Path,
    request: ScrapeRequest<'_>,
) -> anyhow::Result<ScrapeOutcome> {
    let ScrapeRequest {
        name,
        year,
        item_type,
        sources: providers,
        media_path,
        nfo_path,
        image_paths: local_image_paths,
        language: lang,
        proxy_url,
        options,
        ..
    } = request;
    let item_id = *version_id;
    let initial_row = match emby_db::repo::items::get_by_id(pool, item_id).await? {
        Some(row) => row,
        None => {
            debug!(item_id = %item_id, name = %name, "Skipping scrape for missing media version");
            return Ok(ScrapeOutcome::NoMatch);
        }
    };
    if initial_row.is_locked() {
        info!(
            item_id = %item_id,
            name = %name,
            "Skipping metadata scrape because item has LockData enabled"
        );
        return Ok(ScrapeOutcome::SkippedLocked);
    }

    let media_type = match item_type {
        "Movie" => MediaType::Movie,
        "Series" => MediaType::Series,
        "Season" => MediaType::Season,
        "Episode" => MediaType::Episode,
        _ => MediaType::Movie,
    };

    let allow_dedup_reuse = options.reuse_existing_canonical
        && !options.replace_metadata
        && !options.replace_images
        && options.replace_local_image_paths.is_empty()
        && !options.force_title_search
        && !options.fill_missing_only;

    // Level-1 single-flight guard on the initial entity prevents concurrent
    // scrapes (including manual / forced refreshes and local sidecar imports)
    // on the same entity from racing remote requests, DB updates, or NFO writes.
    let _entity_single_flight_guard = GLOBAL_SCRAPE_SINGLE_FLIGHT
        .lock(&format!("entity:{}", initial_row.entity_id))
        .await;

    // ── Step 1: 读取 NFO（priority=0，最高优先级）与路径 Provider ID 标记 ──
    let local_nfo = LocalNfo::prepare(media_path, nfo_path, item_type, options).await;
    let local = local_nfo.metadata.as_ref();
    let lock_data = local.is_some_and(|nfo| nfo.lock_data);
    let allow_dedup_reuse =
        allow_dedup_reuse && !lock_data && local.is_none_or(|nfo| nfo.locked_fields.is_empty());
    let mut all_results: Vec<_> = local_nfo.metadata.into_iter().map(|nfo| (0, nfo)).collect();

    let ordered_providers = ordered_metadata_sources(providers, options, lock_data);
    let image_providers = ordered_images(providers, options);
    let has_image_providers = !image_providers.is_empty();
    let tvdb_available = ordered_providers
        .iter()
        .any(|src| src.name == "TheTvDb" && src.provider.supports(media_type));

    // Reload after acquiring the Level-1 entity lock so a sibling that finished
    // scraping while we waited is observed immediately.
    let current_row = match emby_db::repo::items::get_by_id(pool, item_id).await? {
        Some(row) => row,
        None => return Ok(ScrapeOutcome::NoMatch),
    };

    if current_row.is_locked() {
        return Ok(ScrapeOutcome::SkippedLocked);
    }
    let mut session = ScrapeSession {
        pool,
        item_id,
        row: &current_row,
        name,
        item_type,
        media_type,
        media_path,
        local_image_paths,
        cache_dir,
        lang,
        proxy_url,
        options,
        collection_provider: providers
            .iter()
            .find_map(|source| source.provider.tmdb_collection_provider()),
        has_image_providers,
        tvdb_available,
        allow_dedup_reuse,
        provider_guard: None,
    };
    let mut identity = IdentityResolution::new(
        &current_row.provider_ids,
        all_results.first().map(|(_, result)| result),
        media_path,
        item_type,
        options,
    );
    let result = async {
        if let Some(outcome) = session.reuse_local(&identity).await? {
            return Ok(outcome);
        }
        if !lock_data
            && let Some(outcome) = session
                .resolve_providers(
                    &ordered_providers,
                    year,
                    &mut identity,
                    &mut all_results,
                    &image_providers,
                )
                .await?
        {
            return Ok(outcome);
        }

        // ── Step 3: 合并所有结果 ──────────────────────────────────────────
        let mut merged = merge(&all_results);
        // A path tag can guide lookup, but only a verified provider or local
        // metadata may persist it. Preserve aliases from the accepted DB identity.
        if !identity.replace_stored {
            let stored = provider_ids_json_to_map(&current_row.provider_ids);
            merge_provider_ids(&mut merged.provider_ids, &stored);
        }

        persist_scrape(
            &mut session,
            &merged,
            identity.replaces_bindings(),
            &ordered_providers,
            &image_providers,
            local_nfo.write_path.as_deref(),
        )
        .await
    }
    .await;
    *version_id = session.item_id;
    result
}

async fn persist_scrape(
    session: &mut ScrapeSession<'_>,
    merged: &MetadataResult,
    replace_provider_ids: bool,
    ordered_providers: &[&ScrapeSource<'_>],
    image_providers: &[&ScrapeSource<'_>],
    nfo_write_path: Option<&Path>,
) -> anyhow::Result<ScrapeOutcome> {
    let pool = session.pool;
    let name = session.name;
    let item_type = session.item_type;
    let image_lang = session
        .options
        .preferred_image_language
        .as_deref()
        .unwrap_or(session.lang);

    // Bind the file version to its canonical work before importing artwork.
    // This makes two parallel version scrapes share one entity, normalized
    // identity mapping, image records, and cache filename prefix.
    let provider_ids_json = serde_json::to_value(&merged.provider_ids)?;
    let item_id = update_metadata(
        pool,
        session.item_id,
        &MediaItemUpdate {
            provider_ids: Some(provider_ids_json.clone()),
            replace_provider_ids,
            ..Default::default()
        },
    )
    .await?;
    session.item_id = item_id;
    let existing_row = emby_db::repo::items::get_by_id(pool, item_id)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("Media version {item_id} disappeared during metadata scrape")
        })?;
    // Re-check `is_locked` AFTER binding to the canonical entity: a newly
    // discovered second version can bind onto an already-locked work, or a user
    // could enable LockData while upstream HTTP requests were in flight.
    if existing_row.is_locked() {
        info!(
            item_id = %item_id,
            entity_id = %existing_row.entity_id,
            name = %name,
            "Canonical entity has LockData enabled; keeping version binding without overwriting locked metadata or artwork"
        );
        return Ok(ScrapeOutcome::SkippedLocked);
    }
    let dispatch = refresh_artwork(session, &existing_row, image_providers, image_lang, merged)
        .await?
        .dispatch;
    let update = metadata_update(
        session,
        &existing_row,
        merged,
        provider_ids_json,
        replace_provider_ids,
    );
    let metadata_item_id = update_metadata(pool, item_id, &update).await?;
    session.item_id = metadata_item_id;
    let hierarchy_item_id = canonical_hierarchy_version_id(pool, metadata_item_id)
        .await?
        .unwrap_or(metadata_item_id);
    refresh_related_metadata(
        session,
        metadata_item_id,
        hierarchy_item_id,
        ordered_providers,
        merged,
        &update,
    )
    .await?;
    info!("Scraped '{}' successfully", name);

    // ── Step 6: 写入 NFO（SaveLocalMetadata；FillMissing 追更模式不覆盖用户 NFO）──
    if !merged.lock_data {
        save_local_nfo(nfo_write_path, merged, item_type).await;
    }

    Ok(finish_collection(
        session,
        existing_row.library_id,
        image_lang,
        update,
        dispatch,
    )
    .await)
}

async fn refresh_related_metadata(
    session: &ScrapeSession<'_>,
    metadata_item_id: i64,
    hierarchy_item_id: i64,
    ordered_providers: &[&ScrapeSource<'_>],
    merged: &MetadataResult,
    update: &MediaItemUpdate,
) -> anyhow::Result<()> {
    let pool = session.pool;
    let name = session.name;
    let item_type = session.item_type;
    let lang = session.lang;
    if update.people.is_some() {
        materialize_people(
            pool,
            metadata_item_id,
            merged,
            ordered_providers,
            session.cache_dir,
            lang,
            session.proxy_url,
        )
        .await;
    }
    if item_type == "Series"
        && !merged.lock_data
        && let Err(error) =
            persist_series_episode_catalog(pool, hierarchy_item_id, ordered_providers, merged, lang)
                .await
    {
        warn!("Failed to refresh remote episode catalogue for '{name}': {error}");
    }
    match (item_type, update.name.as_deref()) {
        ("Series", Some(title)) => propagate_series_name(pool, hierarchy_item_id, title).await?,
        ("Season", Some(title)) => propagate_season_name(pool, hierarchy_item_id, title).await?,
        _ => {}
    }
    Ok(())
}

fn metadata_update(
    session: &ScrapeSession<'_>,
    existing_row: &MediaItemRow,
    merged: &MetadataResult,
    provider_ids_json: serde_json::Value,
    replace_provider_ids: bool,
) -> MediaItemUpdate {
    let media_type = session.media_type;
    let item_type = session.item_type;
    let options = session.options;
    // ── Step 5: 构建数据库更新 ────────────────────────────────────────
    let external_urls = build_external_urls(merged, media_type);

    let people = people_json(merged);
    let genres_val = serde_json::to_value(&merged.genres).unwrap_or(serde_json::json!([]));
    let studios_val = serde_json::to_value(&merged.studios).unwrap_or(serde_json::json!([]));
    let tags_val = serde_json::to_value(&merged.tags).unwrap_or(serde_json::json!([]));

    let premiere_date = parse_metadata_date(merged.premiere_date.as_deref());
    let end_date = parse_metadata_date(merged.end_date.as_deref());
    let run_time_ticks = merged
        .runtime_minutes
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes as i64 * 60 * 10_000_000);
    let locked: Vec<_> = existing_row
        .locked_fields
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let is_locked = |field: &str| field_locked(&locked, field);
    let extra_data = metadata_extra_data(merged, &locked);
    let can_update = |missing: bool| !options.fill_missing_only || missing;
    let existing_json_array_empty =
        |value: &serde_json::Value| value.as_array().is_none_or(Vec::is_empty);

    let replace_title = !options.fill_missing_only
        || is_placeholder_episode_title(&existing_row.name)
        || (options.refresh_non_chinese_title
            && !emby_core::chinese::contains_hanzi(&existing_row.name)
            && merged
                .title
                .as_deref()
                .is_some_and(emby_core::chinese::contains_hanzi));
    let resolved_name = merged
        .title
        .clone()
        .filter(|_| replace_title && !is_locked("Name"));

    let resolved_sort_name = if is_locked("SortName")
        || (field_locked(&merged.locked_fields, "SortName") && merged.sort_title.is_none())
    {
        None
    } else if options.fill_missing_only {
        resolved_name.as_ref().map(|t| t.to_lowercase())
    } else {
        merged
            .sort_title
            .clone()
            .or_else(|| resolved_name.as_ref().map(|t| t.to_lowercase()))
    };

    let resolved_run_time_ticks = if is_locked("Runtime") || existing_row.run_time_ticks.is_some() {
        None
    } else {
        run_time_ticks
    };

    let choose_text = |field: &str, existing: &Option<String>, incoming: &Option<String>| {
        let missing = existing
            .as_deref()
            .is_none_or(|text| text.trim().is_empty());
        if !is_locked(field) && can_update(missing) {
            incoming.clone()
        } else {
            None
        }
    };
    let choose_array = |field: &str, existing: &serde_json::Value, incoming: serde_json::Value| {
        if is_locked(field) {
            return None;
        }
        let incoming_empty = incoming.as_array().is_none_or(Vec::is_empty);
        let existing_empty = existing_json_array_empty(existing);
        if incoming_empty && (merged.lock_data || field_locked(&merged.locked_fields, field)) {
            return None;
        }
        if options.fill_missing_only {
            return (existing_empty && !incoming_empty).then_some(incoming);
        }
        if !options.replace_metadata && !existing_empty && incoming_empty {
            return None;
        }
        Some(incoming)
    };

    let resolved_people = choose_array("Cast", &existing_row.people, people);
    let resolved_genres = choose_array("Genres", &existing_row.genres, genres_val);
    let resolved_studios = choose_array("Studios", &existing_row.studios, studios_val);
    let resolved_tags = choose_array("Tags", &existing_row.tags, tags_val);

    let index_number = match item_type {
        "Season" => merged.season_number,
        "Episode" => merged.episode_number,
        _ => None,
    };
    MediaItemUpdate {
        is_locked: merged.lock_data.then_some(true),
        locked_fields: merged_lock_fields(&locked, &merged.locked_fields),
        name: resolved_name,
        original_title: choose_text(
            "OriginalTitle",
            &existing_row.original_title,
            &merged.original_title,
        ),
        sort_name: resolved_sort_name,
        overview: choose_text("Overview", &existing_row.overview, &merged.overview),
        tagline: choose_text("Tagline", &existing_row.tagline, &merged.tagline),
        production_year: merged.year.filter(|_| {
            !is_locked("ProductionYear") && can_update(existing_row.production_year.is_none())
        }),
        community_rating: merged.community_rating.filter(|_| {
            !is_locked("CommunityRating") && can_update(existing_row.community_rating.is_none())
        }),
        official_rating: choose_text(
            "OfficialRating",
            &existing_row.official_rating,
            &merged.official_rating,
        ),
        premiere_date: premiere_date.filter(|_| {
            !is_locked("PremiereDate") && can_update(existing_row.premiere_date.is_none())
        }),
        end_date: end_date
            .filter(|_| !is_locked("EndDate") && can_update(existing_row.end_date.is_none())),
        run_time_ticks: resolved_run_time_ticks,
        index_number: index_number.filter(|_| {
            !is_locked("IndexNumber") && can_update(existing_row.index_number.is_none())
        }),
        parent_index_number: merged.season_number.filter(|_| {
            item_type == "Episode"
                && !is_locked("ParentIndexNumber")
                && can_update(existing_row.parent_index_number.is_none())
        }),
        provider_ids: Some(provider_ids_json),
        replace_provider_ids,
        people: resolved_people,
        genres: resolved_genres,
        studios: resolved_studios,
        tags: resolved_tags,
        external_urls: Some(external_urls),
        extra_data,
        tmdb_collection_id: merged
            .collection_id
            .as_deref()
            .filter(|_| !is_locked("Collection"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        tmdb_collection_name: merged
            .collection_name
            .as_deref()
            .filter(|_| !is_locked("Collection"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        ..Default::default()
    }
}

fn merged_lock_fields(existing: &[String], local: &[String]) -> Option<serde_json::Value> {
    if local.is_empty() {
        return None;
    }
    let mut fields = existing.to_vec();
    for field in local {
        if !field_locked(&fields, field) {
            fields.push(field.clone());
        }
    }
    Some(serde_json::json!(fields))
}

async fn persist_series_episode_catalog(
    pool: &PgPool,
    series_id: i64,
    sources: &[&ScrapeSource<'_>],
    merged: &MetadataResult,
    language: &str,
) -> anyhow::Result<()> {
    for source in sources {
        let Some(provider_id_key) = metadata_provider_key(source.name) else {
            continue;
        };
        let Some(external_id) = merged
            .provider_ids
            .get(provider_id_key)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };

        let catalog = source
            .provider
            .get_episode_catalog(external_id, Some(language))
            .await
            .and_then(catalog_for_replacement);
        match catalog {
            Ok(entries) => {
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

// The database deletes the old catalogue before inserting the replacement.
// Reject the entire batch if any coordinate is invalid or ambiguous.
fn catalog_for_replacement(
    entries: Vec<EpisodeCatalogEntry>,
) -> AppResult<Vec<RemoteEpisodeCatalogEntry>> {
    let mut coordinates = HashSet::with_capacity(entries.len());
    for entry in &entries {
        let key = (entry.season_number, entry.episode_number);
        if key.0 < 0 || key.1 < 0 || !coordinates.insert(key) {
            return Err(AppError::BadGateway(format!(
                "Invalid or duplicate episode coordinate {key:?}"
            )));
        }
    }
    Ok(entries
        .into_iter()
        .map(remote_episode_catalog_entry)
        .collect())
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

fn parse_metadata_date(value: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    value
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .map(|d| d.and_time(chrono::NaiveTime::MIN).and_utc())
}

fn normalize_series_status(status: &str) -> String {
    match status.trim().to_ascii_lowercase().as_str() {
        "returning series" | "continuing" | "in production" | "planned" => "Continuing".into(),
        "ended" | "canceled" | "cancelled" => "Ended".into(),
        "" => String::new(),
        _ => status.trim().to_string(),
    }
}

fn metadata_extra_data(meta: &MetadataResult, locked: &[String]) -> Option<serde_json::Value> {
    let mut object = serde_json::Map::new();
    if !field_locked(locked, "Status")
        && let Some(status) = meta
            .status
            .as_deref()
            .map(normalize_series_status)
            .filter(|status| !status.is_empty())
    {
        object.insert("Status".into(), serde_json::Value::String(status));
    }
    if !field_locked(locked, "ProductionLocations") && !meta.production_locations.is_empty() {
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

    if let Some(bangumi) = provider_id(&meta.provider_ids, "Bangumi") {
        let url = match media_type {
            MediaType::Episode => Some(format!("https://bgm.tv/ep/{bangumi}")),
            MediaType::Movie | MediaType::Series | MediaType::Season => {
                Some(format!("https://bgm.tv/subject/{bangumi}"))
            }
            MediaType::Person => None,
        };
        if let Some(url) = url {
            push_external_url(&mut urls, "Bangumi", url);
        }
    }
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
    if let Some(tmdb) = provider_id(&meta.provider_ids, "Tmdb")
        && let Some(url) = tmdb_external_url(meta, media_type, tmdb)
    {
        push_external_url(&mut urls, "TheMovieDb", url);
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

fn provider_ids_json_to_map(value: &serde_json::Value) -> HashMap<String, String> {
    let Some(object) = value.as_object() else {
        return HashMap::new();
    };
    let mut ids = HashMap::new();
    for (key, value) in object {
        if let Some(id) = value.as_str() {
            insert_provider_id(&mut ids, key, id);
        }
    }
    ids
}

struct SeriesContext {
    ids: HashMap<String, String>,
    parent_index_number: Option<i32>,
    index_number: Option<i32>,
}

impl From<emby_db::repo::items::SeriesHierarchy> for SeriesContext {
    fn from(row: emby_db::repo::items::SeriesHierarchy) -> Self {
        Self {
            ids: provider_ids_json_to_map(&row.provider_ids),
            parent_index_number: row.parent_index_number,
            index_number: row.index_number,
        }
    }
}

/// Cache both hits and misses for one stage. Artwork starts a fresh lookup
/// after canonical version binding, which can change the parent series.
struct SeriesLookup<'a> {
    pool: &'a PgPool,
    item_id: i64,
    row: tokio::sync::OnceCell<Option<SeriesContext>>,
}

impl<'a> SeriesLookup<'a> {
    fn new(pool: &'a PgPool, item_id: i64) -> Self {
        Self {
            pool,
            item_id,
            row: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> sqlx::Result<Option<&SeriesContext>> {
        self.row
            .get_or_try_init(|| async {
                emby_db::repo::items::series_hierarchy(self.pool, self.item_id)
                    .await
                    .map(|row| row.map(SeriesContext::from))
            })
            .await
            .map(Option::as_ref)
    }

    async fn key(&self, media_type: MediaType, provider: &str) -> sqlx::Result<Option<String>> {
        let Some(row) = self.get().await? else {
            return Ok(None);
        };
        let Some(series_id) = row.ids.get(provider) else {
            return Ok(None);
        };
        Ok(match media_type {
            MediaType::Season => row
                .index_number
                .map(|season| format!("{series_id}:{season}")),
            MediaType::Episode => row
                .parent_index_number
                .zip(row.index_number)
                .map(|(season, episode)| format!("{series_id}:{season}:{episode}")),
            _ => None,
        })
    }
}
