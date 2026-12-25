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
        find_canonical_entity_row_by_provider, find_scraped_episode_by_hierarchy, update_metadata,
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

mod enrichment;
use enrichment::{ActorBatch, ActorEnrichmentQueue};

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

/// Returns true when an incoming local hint (NFO or filename/folder tag)
/// specifies a trusted provider ID that explicitly contradicts `existing`.
pub fn has_conflicting_provider_id(
    existing: &serde_json::Value,
    incoming: &HashMap<String, String>,
) -> bool {
    compare_identity(&provider_ids_json_to_map(existing), incoming) == IdentityMatch::Conflict
}

/// Returns true when a canonical `media_entities` row already has complete
/// scraped metadata and required artwork, so newly ingested sibling versions
/// can bind directly without redundant remote TMDB/TVDB/FanArt calls.
pub fn entity_metadata_is_complete(
    row: &MediaItemRow,
    options: &ScrapeOptions,
    has_image_providers: bool,
    tvdb_available: bool,
) -> bool {
    if !options.reuse_existing_canonical
        || options.replace_metadata
        || options.replace_images
        || options.force_title_search
        || options.fill_missing_only
    {
        return false;
    }
    if row.is_locked() {
        return true;
    }
    let Some(provider_obj) = row.provider_ids.as_object() else {
        return false;
    };
    let has_trusted_identity = TRUSTED_PROVIDERS.iter().any(|provider| {
        provider_obj.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(provider) && v.as_str().is_some_and(|id| !id.trim().is_empty())
        })
    });
    if !has_trusted_identity {
        return false;
    }

    // Distinguish a fully completed Step-5 scrape from an interrupted Step-3
    // provider binding stub.
    let has_populated_metadata = row
        .external_urls
        .as_array()
        .is_some_and(|arr| !arr.is_empty())
        || row
            .overview
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || row.premiere_date.is_some()
        || row.community_rating.is_some()
        || row.people.as_array().is_some_and(|arr| !arr.is_empty())
        || row.genres.as_array().is_some_and(|arr| !arr.is_empty());
    if !has_populated_metadata {
        return false;
    }

    // For Movie/Series/Season, require a Primary image when remote image
    // fetchers are enabled and Primary limit > 0. Episodes frequently lack
    // stills on TMDB even after a successful scrape.
    let wants_remote_primary = has_image_providers
        && options.image_limit("Primary") > 0
        && (!options.image_fetchers_configured || !options.image_fetcher_order.is_empty());
    let wants_titlecard = options.image_fetchers_configured
        && options
            .image_fetcher_order
            .iter()
            .any(|name| fetcher_matches("Posterizarr", name));
    if wants_remote_primary && (wants_titlecard || !row.r#type.eq_ignore_ascii_case("Episode")) {
        let has_primary = row
            .image_tags
            .get("Primary")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|tag| !tag.trim().is_empty());
        if !has_primary {
            return false;
        }
    }

    // Do not skip when a Movie is still missing its TVDB crosswalk while TVDB
    // is configured and enabled.
    let tvdb_enabled = !options.metadata_fetchers_configured
        || options
            .metadata_fetcher_order
            .iter()
            .any(|name| fetcher_matches("TheTvDb", name));
    if tvdb_available && tvdb_enabled && row.r#type.eq_ignore_ascii_case("Movie") {
        let has_tvdb = provider_obj.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("Tvdb") && v.as_str().is_some_and(|id| !id.trim().is_empty())
        });
        if !has_tvdb {
            return false;
        }
    }

    true
}

/// Returns true when an episode name looks like an unlocalized placeholder
/// (e.g. `第 5 集`, `第05话`, `Episode 5`, `Ep. 05`, `E05`, `S01E05`, or pure digits).
pub fn is_placeholder_episode_title(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }

    // Chinese placeholders: 第 5 集 / 第05话 / 第12話 / 第3回 / 第1期
    if let Some(rest) = trimmed.strip_prefix('第') {
        let rest = rest.trim();
        let rest = rest
            .strip_suffix('集')
            .or_else(|| rest.strip_suffix('话'))
            .or_else(|| rest.strip_suffix('話'))
            .or_else(|| rest.strip_suffix('回'))
            .or_else(|| rest.strip_suffix('期'))
            .map(str::trim);
        if let Some(digits) = rest
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["episode", "ep.", "ep", "e"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits = rest.trim_start_matches([' ', '.', '#', '-', '_']).trim();
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }

    // S01E05 / S1E12 style
    if let Some(rest) = lower.strip_prefix('s')
        && let Some((season_part, ep_part)) = rest.split_once('e')
        && !season_part.is_empty()
        && !ep_part.is_empty()
        && season_part.chars().all(|c| c.is_ascii_digit())
        && ep_part.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }

    false
}

/// Per-image-type download constraint from `TypeOptions[].ImageOptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageOptionConfig {
    pub image_type: String,
    pub limit: usize,
    pub min_width: u32,
}

/// 刮削选项，从媒体库 LibraryOptions 读取
#[derive(Debug, Clone, Default)]
pub struct ScrapeOptions {
    pub library_name: Option<String>,
    /// 是否读取本地元数据（NFO reader）。Emby 默认启用；可由媒体库配置禁用。
    pub read_local_metadata: bool,
    /// 是否将元数据写入 NFO 文件（SaveLocalMetadata）
    pub save_local_metadata: bool,
    /// 是否将下载到的图片同步保存到媒体文件夹（SaveArtworkIntoMediaFolders）
    pub save_artwork_into_media_folders: bool,
    /// 刮削源顺序，如 ["TheMovieDb", "TheTvDb"]（来自 TypeOptions）。
    /// 当 `metadata_fetchers_configured` 为 false 时，空数组表示调用方没有
    /// 指定下载器，保留旧的默认源行为；为 true 时则表示用户明确关闭全部。
    pub metadata_fetcher_order: Vec<String>,
    pub metadata_fetchers_configured: bool,
    /// 图片源顺序，如 ["TheMovieDb", "FanArt"]（来自 TypeOptions）。
    /// 与元数据下载器相同，需要区分缺省和用户明确关闭全部的空数组。
    pub image_fetcher_order: Vec<String>,
    pub image_fetchers_configured: bool,
    /// 图片类型抓取数量与最小宽度配置（来自 TypeOptions[].ImageOptions）。
    /// 空数组表示使用 Emby 默认策略。
    pub image_options: Vec<ImageOptionConfig>,
    /// 首选图片语言（来自 PreferredImageLanguage；"none" 表示无字图优先）。
    pub preferred_image_language: Option<String>,
    /// 是否允许搜索成人内容元数据（EnableAdultMetadata）。
    pub enable_adult_metadata: bool,
    /// 电影刮削后是否自动导入 TMDB 合集（ImportCollections）。
    pub import_collections: bool,
    /// 自动创建合集所需最少电影数量（MinCollectionItems，默认 2）。
    pub min_collection_items: usize,
    /// Scanner-only repair mode: ignore a previously scraped provider identity
    /// after the parser's stable title/search hint changes.
    pub force_title_search: bool,
    /// Forced metadata refresh: replace unlocked fields with freshly fetched
    /// metadata only after remote/NFO retrieval succeeds.
    pub replace_metadata: bool,
    /// Forced image refresh: download fresh artwork first, then atomically
    /// replace stored entity artwork and clean up old unreferenced blobs.
    pub replace_images: bool,
    /// Watcher-triggered local sidecar artwork refresh: replace ONLY the slots
    /// matched by these specific paths when the file content hash differs from
    /// the stored tag, leaving all other slots (e.g. Posterizarr/manual art) intact.
    pub replace_local_image_paths: Vec<PathBuf>,
    /// Catch-up fill-missing mode: populate only empty/placeholder fields and
    /// missing images without overwriting non-empty existing metadata.
    pub fill_missing_only: bool,
    /// Under `fill_missing_only`, replace a non-Chinese episode title when a
    /// remote provider supplies a Chinese title containing Hanzi.
    pub refresh_non_chinese_title: bool,
    /// Defer automatic TMDB collection syncing so batch scanners can sync each
    /// touched collection ID once per scan instead of once per movie.
    pub defer_collection_sync: bool,
    /// Allow scanner-ingested versions to reuse an already-complete canonical
    /// entity without making redundant remote provider calls. Kept `false` for
    /// manual refreshes so editing a local NFO and clicking Refresh always
    /// applies the updated local metadata.
    pub reuse_existing_canonical: bool,
}

impl ScrapeOptions {
    /// Build canonical scrape options from a library's `LibraryOptions` JSON
    /// for the given Emby item type (`"Movie"`, `"Series"`, `"Season"`, `"Episode"`).
    pub fn from_library_options(lib_opts: &serde_json::Value, item_type: &str) -> Self {
        let type_options = matching_type_options(lib_opts, item_type);
        let (metadata_fetcher_order, metadata_fetchers_configured) = type_options
            .map(|opts| configured_fetcher_order(opts, "MetadataFetcherOrder", "MetadataFetchers"))
            .unwrap_or_default();
        let (mut image_fetcher_order, image_fetchers_configured) = type_options
            .map(|opts| configured_fetcher_order(opts, "ImageFetcherOrder", "ImageFetchers"))
            .unwrap_or_default();
        // Other providers historically inherit the first TypeOptions entry.
        // Never infer a Posterizarr opt-in from a different item type.
        if !type_options.is_some_and(|entry| {
            entry["Type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case(item_type))
        }) {
            image_fetcher_order.retain(|name| !fetcher_matches("Posterizarr", name));
        }
        let image_options = type_options
            .and_then(|opts| opts.get("ImageOptions"))
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|entry| {
                        let image_type = entry
                            .get("Type")
                            .and_then(serde_json::Value::as_str)?
                            .trim()
                            .to_string();
                        if image_type.is_empty() {
                            return None;
                        }
                        let limit = entry
                            .get("Limit")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(1)
                            .min(10);
                        let min_width = entry
                            .get("MinWidth")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(0);
                        Some(ImageOptionConfig {
                            image_type,
                            limit,
                            min_width,
                        })
                    })
                    .collect::<Vec<_>>()
            })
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
        let preferred_image_language = lib_opts
            .get("PreferredImageLanguage")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        let min_collection_items = lib_opts
            .get("MinCollectionItems")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(2)
            .clamp(1, 50);

        Self {
            library_name: None,
            read_local_metadata: nfo_reader_enabled,
            save_local_metadata: lib_opts
                .get("SaveLocalMetadata")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            save_artwork_into_media_folders: lib_opts
                .get("SaveArtworkIntoMediaFolders")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            metadata_fetcher_order,
            metadata_fetchers_configured,
            image_fetcher_order,
            image_fetchers_configured,
            image_options,
            preferred_image_language,
            enable_adult_metadata: lib_opts
                .get("EnableAdultMetadata")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            import_collections: lib_opts
                .get("ImportCollections")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            min_collection_items,
            force_title_search: false,
            replace_metadata: false,
            replace_images: false,
            replace_local_image_paths: Vec::new(),
            fill_missing_only: false,
            refresh_non_chinese_title: false,
            defer_collection_sync: false,
            reuse_existing_canonical: false,
        }
    }

    pub fn image_limit(&self, image_type: &str) -> usize {
        if let Some(opt) = self
            .image_options
            .iter()
            .find(|o| o.image_type.eq_ignore_ascii_case(image_type))
        {
            return opt.limit;
        }
        match image_type {
            "Primary" | "Backdrop" | "Logo" | "Thumb" | "Banner" => 1,
            _ => 0,
        }
    }

    pub fn image_min_width(&self, image_type: &str) -> u32 {
        if let Some(opt) = self
            .image_options
            .iter()
            .find(|o| o.image_type.eq_ignore_ascii_case(image_type))
        {
            return opt.min_width;
        }
        0
    }
}

pub fn posterizarr_enabled(lib: &serde_json::Value, item_type: &str) -> bool {
    matching_type_options(lib, item_type).is_some_and(|entry| {
        entry["Type"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case(item_type))
            && string_array(entry, "ImageFetchers")
                .iter()
                .any(|f| fetcher_matches("Posterizarr", f))
    })
}

pub fn matching_type_options<'a>(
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

pub fn configured_fetcher_order(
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

pub fn string_array(value: &serde_json::Value, key: &str) -> Vec<String> {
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

/// 单个刮削源
pub struct ScrapeSource<'a> {
    pub name: &'a str,
    pub priority: u32,
    pub provider: &'a dyn MetadataProvider,
}

/// Shared factory for TMDB / TVDB / FanArt / Bangumi providers wired to the
/// process-wide `AppState` rate limiters and TVDB token cache.
#[derive(Clone, Default)]
pub struct ProviderBundle {
    pub posterizarr: Option<Arc<PosterizarrImageFetcher>>,
    pub tmdb: Option<Arc<crate::tmdb::TmdbProvider>>,
    pub tvdb: Option<Arc<crate::tvdb::TvdbProvider>>,
    pub fanart: Option<Arc<crate::fanart::FanartProvider>>,
    pub bangumi: Option<Arc<crate::bangumi::BangumiProvider>>,
}

impl ProviderBundle {
    pub fn from_app_state(
        state: &emby_core::state::AppState,
        rt: &emby_core::state::RuntimeConfig,
        language: &str,
        country_code: &str,
    ) -> Self {
        let proxy_url = rt.http_proxy.as_deref();
        let tmdb = emby_core::state::non_empty_config_value(rt.tmdb_api_key.clone()).map(|key| {
            Arc::new(
                crate::tmdb::TmdbProvider::with_proxy(key, 5, proxy_url)
                    .with_shared_rate_limiter(state.tmdb_rate_limiter.clone())
                    .with_language(language)
                    .with_country(country_code),
            )
        });
        let tvdb = emby_core::state::non_empty_config_value(rt.tvdb_api_key.clone()).map(|key| {
            Arc::new(
                crate::tvdb::TvdbProvider::with_proxy(key, 3, proxy_url)
                    .with_shared_rate_limiter(state.tvdb_rate_limiter.clone())
                    .with_shared_token(state.tvdb_token.clone()),
            )
        });
        let fanart =
            emby_core::state::non_empty_config_value(rt.fanart_api_key.clone()).map(|key| {
                Arc::new(
                    crate::fanart::FanartProvider::with_proxy(key, 3, proxy_url)
                        .with_shared_rate_limiter(state.fanart_rate_limiter.clone()),
                )
            });
        let bangumi = Some(Arc::new(
            crate::bangumi::BangumiProvider::with_proxy(
                emby_core::state::non_empty_config_value(rt.bangumi_access_token.clone()),
                2,
                proxy_url,
            )
            .with_shared_rate_limiter(state.bangumi_rate_limiter.clone()),
        ));
        let posterizarr = rt
            .posterizarr
            .enabled
            .then(|| PosterizarrImageFetcher::new(rt.posterizarr.clone()).map(Arc::new))
            .transpose()
            .unwrap_or_else(|_| {
                warn!("Cannot initialize Posterizarr");
                None
            });
        Self {
            tmdb,
            tvdb,
            fanart,
            bangumi,
            posterizarr,
        }
    }

    /// Bind cancellation to this job without changing other users of the same
    /// rate limiters or token cache, even if the bundle was already cloned.
    pub fn with_cancellation(mut self, cancel_rx: watch::Receiver<bool>) -> Self {
        if let Some(tmdb) = &mut self.tmdb {
            Arc::make_mut(tmdb).http.cancel_rx = Some(cancel_rx.clone());
        }
        if let Some(tvdb) = &mut self.tvdb {
            Arc::make_mut(tvdb).http.cancel_rx = Some(cancel_rx.clone());
        }
        if let Some(bangumi) = &mut self.bangumi {
            Arc::make_mut(bangumi).http.cancel_rx = Some(cancel_rx.clone());
        }
        if let Some(fetcher) = &mut self.posterizarr {
            Arc::make_mut(fetcher).cancel_rx = Some(cancel_rx.clone());
        }
        if let Some(fanart) = &mut self.fanart {
            Arc::make_mut(fanart).http.cancel_rx = Some(cancel_rx);
        }
        self
    }

    /// Bypass reads from the shared response cache on explicit refreshes and
    /// catch-up runs while still populating the cache with the fresh response.
    pub fn without_response_cache(mut self) -> Self {
        if let Some(tmdb) = &mut self.tmdb {
            Arc::make_mut(tmdb).http.bypass_cache = true;
        }
        if let Some(tvdb) = &mut self.tvdb {
            Arc::make_mut(tvdb).http.bypass_cache = true;
        }
        if let Some(fanart) = &mut self.fanart {
            Arc::make_mut(fanart).http.bypass_cache = true;
        }
        if let Some(bangumi) = &mut self.bangumi {
            Arc::make_mut(bangumi).http.bypass_cache = true;
        }
        self
    }

    pub fn scrape_sources(&self) -> Vec<ScrapeSource<'_>> {
        let mut sources = Vec::with_capacity(5);
        if let Some(ref tmdb) = self.tmdb {
            sources.push(ScrapeSource {
                name: "TheMovieDb",
                priority: 1,
                provider: tmdb.as_ref(),
            });
        }
        if let Some(ref tvdb) = self.tvdb {
            sources.push(ScrapeSource {
                name: "TheTvDb",
                priority: 2,
                provider: tvdb.as_ref(),
            });
        }
        if let Some(ref fanart) = self.fanart {
            sources.push(ScrapeSource {
                name: "FanArt",
                priority: 3,
                provider: fanart.as_ref(),
            });
        }
        if let Some(ref bangumi) = self.bangumi {
            sources.push(ScrapeSource {
                name: "Bangumi",
                priority: 4,
                provider: bangumi.as_ref(),
            });
        }
        if let Some(fetcher) = &self.posterizarr {
            sources.push(ScrapeSource {
                name: "Posterizarr",
                priority: fetcher.priority(),
                provider: fetcher.as_ref(),
            });
        }
        sources
    }

    pub fn has_effective_sources_for_options(&self, options: &ScrapeOptions) -> bool {
        let all = self.scrape_sources();
        !ordered_metadata_sources(&all, options, false).is_empty()
            || !ordered_images(&all, options).is_empty()
    }

    pub fn has_effective_sources_for_library(
        &self,
        lib_opts: &serde_json::Value,
        content_type: &str,
    ) -> bool {
        let item_types: &[&str] = if content_type.eq_ignore_ascii_case("tvshows") {
            &["Series", "Season", "Episode"]
        } else {
            &["Movie"]
        };
        item_types.iter().any(|item_type| {
            self.has_effective_sources_for_options(&ScrapeOptions::from_library_options(
                lib_opts, item_type,
            ))
        })
    }
}

#[derive(Default)]
struct LocalNfo {
    metadata: Option<MetadataResult>,
    write_path: Option<PathBuf>,
}

impl LocalNfo {
    async fn read_checked(path: &Path) -> Result<Option<NfoMetadata>, ()> {
        match parse_file(path).await {
            Ok(metadata) => Ok(Some(metadata)),
            // Opening follows symlinks. Only a missing directory entry is safe
            // to replace with an automatically generated sidecar.
            Err(AppError::IoError(error))
                if error.kind() == std::io::ErrorKind::NotFound
                    && tokio::fs::symlink_metadata(path)
                        .await
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => {
                warn!(
                    path = %path.display(),
                    reason = %error,
                    "Cannot read local NFO, suppressing automatic NFO write for this scrape"
                );
                Err(())
            }
        }
    }

    async fn prepare(
        media_path: Option<&Path>,
        nfo_path: Option<&Path>,
        item_type: &str,
        options: &ScrapeOptions,
    ) -> Self {
        let save = options.save_local_metadata && !options.fill_missing_only;
        let canonical = media_path.map(|path| nfo_path_for_media_item(path, item_type));
        let source = if options.read_local_metadata {
            nfo_path.or(canonical.as_deref())
        } else {
            None
        };
        let metadata = match source {
            Some(path) => match Self::read_checked(path).await {
                Ok(metadata) => metadata.map(nfo_to_metadata_result),
                Err(()) => return Self::default(),
            },
            None => None,
        };

        // A scanner-supplied sidecar can differ from the canonical write target.
        // Validate the target even when local metadata import is disabled.
        let write_path = if save
            && let Some(path) = canonical.as_deref()
            && (source == Some(path) || Self::read_checked(path).await.is_ok())
        {
            canonical
        } else {
            None
        };
        Self {
            metadata,
            write_path,
        }
    }
}

async fn save_local_nfo(path: Option<&Path>, merged: &MetadataResult, item_type: &str) {
    let Some(path) = path else {
        return;
    };
    let nfo_data = build_nfo_data(merged, item_type);
    match write_nfo(path, &nfo_data).await {
        Ok(()) => info!("Wrote NFO: {}", path.display()),
        Err(error) => {
            warn!(path = %path.display(), %error, "Failed to write local NFO after saving metadata");
        }
    }
}

/// Identity evidence is independent of field priority. Manual Identify stores
/// its selected IDs before scraping. A conflicting NFO or an explicit title
/// reset discards the entire old identity, including its other aliases.
struct IdentityResolution {
    ids: HashMap<String, String>,
    hierarchy: HashMap<&'static str, HierarchyLookup>,
    replace_stored: bool,
}

impl IdentityResolution {
    fn take_hierarchy(
        ids: &mut HashMap<String, String>,
        item_type: &str,
    ) -> HashMap<&'static str, HierarchyLookup> {
        let media_type = match item_type {
            "Season" => MediaType::Season,
            "Episode" => MediaType::Episode,
            _ => return HashMap::new(),
        };
        let mut hierarchy = HashMap::new();
        for provider in ["Tmdb", "Tvdb", "Bangumi"] {
            if let Some(key) = ids
                .get(provider)
                .and_then(|id| HierarchyLookup::parse(id, media_type))
            {
                ids.remove(provider);
                hierarchy.insert(provider, key);
            }
        }
        hierarchy
    }

    fn new(
        stored: &serde_json::Value,
        nfo: Option<&MetadataResult>,
        media_path: Option<&Path>,
        item_type: &str,
        options: &ScrapeOptions,
    ) -> Self {
        let mut ids = HashMap::new();
        if let Some(nfo) = nfo {
            merge_provider_ids(&mut ids, &nfo.provider_ids);
        }
        let mut stored = provider_ids_json_to_map(stored);
        let mut hierarchy = Self::take_hierarchy(&mut stored, item_type);
        let replace_stored = options.force_title_search
            || compare_identity(&stored, &ids) == IdentityMatch::Conflict;
        if replace_stored {
            hierarchy.clear();
        } else {
            merge_provider_ids(&mut ids, &stored);
        }
        let mut identity = Self {
            ids,
            hierarchy,
            replace_stored,
        };
        if options.read_local_metadata
            && !options.replace_metadata
            && !replace_stored
            && !identity.is_anchored()
            && let Some(path) = media_path
        {
            let tags = extract_provider_ids_from_path(path, item_type);
            merge_provider_ids(&mut identity.ids, &tags);
        }
        identity
    }

    fn is_anchored(&self) -> bool {
        !self.hierarchy.is_empty()
            || TRUSTED_PROVIDERS
                .iter()
                .any(|key| self.ids.contains_key(*key))
    }

    fn replaces_bindings(&self) -> bool {
        // Promoting even a secondary ID must replace its old normalized
        // binding. An enrichment-only write would reject it as a conflict.
        self.replace_stored || self.hierarchy.keys().any(|key| self.ids.contains_key(*key))
    }

    // Series IDs come exclusively from the accepted identity. Only child
    // items may query a different entity (their parent series) for a key.
    async fn lookup_key(
        &self,
        pool: &PgPool,
        item_id: i64,
        media_type: MediaType,
        provider: &'static str,
    ) -> anyhow::Result<Option<ProviderLookup>> {
        if let Some(key) = self.hierarchy.get(provider) {
            return Ok(Some(ProviderLookup::Hierarchy {
                provider,
                key: key.clone(),
            }));
        }
        let child = matches!(media_type, MediaType::Season | MediaType::Episode);
        if let Some(id) = self.ids.get(provider)
            && !id.contains(':')
            && (provider != "Tmdb" || !child)
        {
            return Ok(Some(ProviderLookup::ById(id.clone())));
        }
        // An explicit selection must not be redirected by an old parent.
        if self.hierarchy.is_empty() && child {
            let id = hierarchy_provider_key(pool, item_id, media_type, provider).await?;
            return Ok(id
                .and_then(|id| HierarchyLookup::parse(&id, media_type))
                .map(|key| ProviderLookup::Hierarchy { provider, key }));
        }
        Ok(None)
    }

    fn accept(&mut self, lookup: &ProviderLookup, result: &MetadataResult) -> bool {
        if let ProviderLookup::Hierarchy { provider, key } = lookup
            && (self
                .hierarchy
                .get(provider)
                .is_some_and(|expected| expected != key)
                || !key.verifies(provider, result))
        {
            return false;
        }
        let detail = compare_identity(&self.ids, &result.provider_ids);
        if detail == IdentityMatch::Conflict {
            return false;
        }
        if let ProviderLookup::Search { evidence, .. } = lookup
            && !self.verifies_search(evidence, &result.provider_ids, detail)
        {
            return false;
        }
        merge_provider_ids(&mut self.ids, &result.provider_ids);
        true
    }

    fn verifies_search(
        &self,
        evidence: &HashMap<String, String>,
        returned_ids: &HashMap<String, String>,
        detail: IdentityMatch,
    ) -> bool {
        let search = compare_identity(&self.ids, evidence);
        if search == IdentityMatch::Conflict
            || compare_identity(evidence, returned_ids) == IdentityMatch::Conflict
        {
            return false;
        }
        !self.is_anchored()
            || search == IdentityMatch::Corroborated
            || detail == IdentityMatch::Corroborated
            || self.is_disjoint_bangumi_family(evidence, returned_ids)
    }

    fn is_disjoint_bangumi_family(
        &self,
        evidence: &HashMap<String, String>,
        returned_ids: &HashMap<String, String>,
    ) -> bool {
        let known_western = has_western_trusted_id(&self.ids)
            || self
                .hierarchy
                .keys()
                .any(|key| matches!(*key, "Tmdb" | "Tvdb"));
        let known_bangumi = has_bangumi_id(&self.ids) || self.hierarchy.contains_key("Bangumi");
        let incoming_western =
            has_western_trusted_id(evidence) || has_western_trusted_id(returned_ids);
        let incoming_bangumi = has_bangumi_id(evidence) || has_bangumi_id(returned_ids);

        (known_bangumi && !known_western && incoming_western && !incoming_bangumi)
            || (known_western && !known_bangumi && incoming_bangumi && !incoming_western)
    }
}

fn has_western_trusted_id(ids: &HashMap<String, String>) -> bool {
    ["Tmdb", "Tvdb", "Imdb"]
        .iter()
        .any(|key| ids.get(*key).is_some_and(|val| !val.trim().is_empty()))
}

fn has_bangumi_id(ids: &HashMap<String, String>) -> bool {
    ids.get("Bangumi").is_some_and(|val| !val.trim().is_empty())
}

enum ProviderLookup {
    ById(String),
    Hierarchy {
        provider: &'static str,
        key: HierarchyLookup,
    },
    Search {
        external_id: String,
        evidence: HashMap<String, String>,
    },
}

impl ProviderLookup {
    fn external_id(&self) -> &str {
        match self {
            Self::ById(id) => id,
            Self::Hierarchy { key, .. } => &key.external_id,
            Self::Search { external_id, .. } => external_id,
        }
    }
}

fn metadata_provider_key(source: &str) -> Option<&'static str> {
    match source {
        "TheMovieDb" => Some("Tmdb"),
        "TheTvDb" => Some("Tvdb"),
        "Bangumi" => Some("Bangumi"),
        _ => None,
    }
}

fn best_search_hit(
    query: &MetadataSearchQuery,
    results: Vec<MetadataSearchResult>,
) -> Option<MetadataSearchResult> {
    let mut best = None;
    let mut best_score = MIN_AUTO_MATCH_SCORE - 1;
    for hit in results {
        if hit.external_id.trim().is_empty() {
            continue;
        }
        let score = match compare_identity(&query.provider_ids, &hit.provider_ids) {
            IdentityMatch::Conflict => continue,
            // An explicit external ID crosswalk can return a localized title.
            IdentityMatch::Corroborated => return Some(hit),
            IdentityMatch::Unrelated => score_search_result(query, &hit),
        };
        if score > best_score {
            best_score = score;
            best = Some(hit);
        }
    }
    best
}

async fn search_candidates(
    provider: &dyn MetadataProvider,
    mut query: MetadataSearchQuery,
) -> AppResult<Option<MetadataSearchResult>> {
    let year = query.year;
    let mut names = title_search_candidates(&query.name);
    if names.is_empty() && !query.provider_ids.is_empty() {
        names.push(String::new());
    }
    for filter in std::iter::once(year).chain(year.map(|_| None)) {
        for name in &names {
            query.name.clone_from(name);
            query.year = filter;
            let results = match provider.search(&query).await {
                Ok(results) => results,
                Err(AppError::NotFound(_)) => continue,
                Err(error) => return Err(error),
            };
            // Dropping the upstream filter must not drop local year evidence.
            query.year = year;
            if let Some(hit) = best_search_hit(&query, results) {
                return Ok(Some(hit));
            }
        }
    }
    Ok(None)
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

#[derive(Default)]
struct LocalArtwork {
    tags: HashMap<String, String>,
    backdrops: Vec<String>,
    added: bool,
}

impl ScrapeSession<'_> {
    async fn load_local_artwork(&self, item_id: i64) -> anyhow::Result<LocalArtwork> {
        let (mut tags, mut backdrops) = existing_image_tags(self.pool, item_id).await?;
        let locked: Vec<String> = self
            .row
            .locked_fields
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if field_locked(&locked, "Images") {
            return Ok(LocalArtwork {
                added: false,
                tags,
                backdrops,
            });
        }
        let changed = apply_local_images(
            self.pool,
            item_id,
            self.media_type,
            self.media_path,
            self.local_image_paths,
            &self.options.replace_local_image_paths,
            &mut tags,
            &mut backdrops,
        )
        .await;
        Ok(LocalArtwork {
            added: changed,
            tags,
            backdrops,
        })
    }

    async fn reuse_by_ids(
        &mut self,
        ids: &HashMap<String, String>,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        for provider in TRUSTED_PROVIDERS {
            let Some(id) = ids.get(provider) else {
                continue;
            };
            let provider = provider.to_ascii_lowercase();
            let id = id.to_ascii_lowercase();
            if self.provider_guard.is_none() {
                let key = format!(
                    "provider:{}:{}:{provider}:{id}",
                    self.row.library_id, self.item_type
                );
                self.provider_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&key).await);
            }
            let Some(target) = find_canonical_entity_row_by_provider(
                self.pool,
                self.row.library_id,
                self.item_type,
                &provider,
                &id,
            )
            .await?
            else {
                continue;
            };
            if let Some(outcome) = self
                .reuse_target(&target, ids, None, &format!("{provider}:{id}"))
                .await?
            {
                return Ok(Some(outcome));
            }
        }
        Ok(None)
    }

    async fn reuse_local(
        &mut self,
        identity: &IdentityResolution,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        if !self.allow_dedup_reuse {
            return Ok(None);
        }
        if !identity.replace_stored
            && entity_metadata_is_complete(
                self.row,
                self.options,
                self.has_image_providers,
                self.tvdb_available,
            )
        {
            if !self.local_image_paths.is_empty() {
                self.load_local_artwork(self.item_id).await?;
            }
            info!(
                item_id = self.item_id,
                "Attached canonical entity is already complete"
            );
            return Ok(Some(ScrapeOutcome::ReusedExisting));
        }
        if identity.is_anchored() {
            return self.reuse_by_ids(&identity.ids).await;
        }
        let (MediaType::Episode, Some(series), Some(season), Some(episode)) = (
            self.media_type,
            self.row.series_id,
            self.row.parent_index_number,
            self.row.index_number,
        ) else {
            return Ok(None);
        };
        let key = format!(
            "provider:{}:Episode:hierarchy:{series}:s{season}:e{episode}",
            self.row.library_id
        );
        self.provider_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&key).await);
        let Some(target) = find_scraped_episode_by_hierarchy(
            self.pool,
            self.row.library_id,
            series,
            season,
            episode,
        )
        .await?
        else {
            return Ok(None);
        };
        self.reuse_target(
            &target,
            &provider_ids_json_to_map(&target.provider_ids),
            Some((series, season, episode)),
            "episode hierarchy coordinates",
        )
        .await
    }

    async fn reuse_target(
        &mut self,
        target_row: &MediaItemRow,
        incoming_provider_ids: &HashMap<String, String>,
        expected_episode_coords: Option<(i64, i32, i32)>,
        reason: &str,
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        let pool = self.pool;
        let item_id = self.item_id;
        let name = self.name;
        if target_row.entity_id == self.row.entity_id {
            return Ok(None);
        }
        if has_conflicting_provider_id(&target_row.provider_ids, incoming_provider_ids) {
            return Ok(None);
        }
        if !entity_metadata_is_complete(
            target_row,
            self.options,
            self.has_image_providers,
            self.tvdb_available,
        ) {
            return Ok(None);
        }
        let incoming_json = serde_json::Value::Object(
            incoming_provider_ids
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect(),
        );
        let bound_id = match attach_version_to_existing_entity(
            pool,
            item_id,
            target_row.entity_id,
            &incoming_json,
            expected_episode_coords,
        )
        .await?
        {
            AttachCanonicalOutcome::Attached(bound_id) => bound_id,
            AttachCanonicalOutcome::TargetChanged => {
                debug!(
                    item_id = %item_id,
                    target_entity_id = %target_row.entity_id,
                    name = %name,
                    reason = %reason,
                    "Canonical reuse target changed or conflicted during attach; proceeding with normal scrape"
                );
                return Ok(None);
            }
        };
        self.item_id = bound_id;
        if target_row.is_locked() {
            info!(
                item_id = %bound_id,
                target_entity_id = %target_row.entity_id,
                name = %name,
                reason = %reason,
                "Attached to locked canonical entity"
            );
            return Ok(Some(ScrapeOutcome::SkippedLocked));
        }
        if !self.local_image_paths.is_empty() {
            self.load_local_artwork(bound_id).await?;
        }
        info!(
            item_id = %bound_id,
            target_entity_id = %target_row.entity_id,
            name = %name,
            reason = %reason,
            "Reused existing canonical entity (skipped redundant remote scrape)"
        );
        Ok(Some(ScrapeOutcome::ReusedExisting))
    }

    async fn provider_lookup(
        &self,
        source: &ScrapeSource<'_>,
        identity: &IdentityResolution,
        search_name: &str,
        search_year: Option<i32>,
        last_error: &mut Option<String>,
    ) -> anyhow::Result<Option<ProviderLookup>> {
        let key = metadata_provider_key(source.name);
        if let Some(provider) = key
            && let Some(lookup) = identity
                .lookup_key(self.pool, self.item_id, self.media_type, provider)
                .await?
        {
            return Ok(Some(lookup));
        }
        if key.is_some() && matches!(self.media_type, MediaType::Season | MediaType::Episode) {
            return Ok(None);
        }
        let query = MetadataSearchQuery {
            name: search_name.to_string(),
            year: search_year,
            media_type: Some(self.media_type),
            provider_ids: identity.ids.clone(),
            language: Some(self.lang.to_string()),
            include_adult: self.options.enable_adult_metadata,
        };
        let first = match search_candidates(source.provider, query).await {
            Ok(Some(hit)) => hit,
            Ok(None) => return Ok(None),
            Err(error) => {
                let error = sanitize_scrape_error(&error.to_string());
                warn!("{} search failed for '{}': {error}", source.name, self.name);
                *last_error = Some(format!("{} search failed: {error}", source.name));
                return Ok(None);
            }
        };
        let mut evidence = HashMap::new();
        merge_provider_ids(&mut evidence, &first.provider_ids);
        if let Some(key) = key {
            evidence.insert(key.to_string(), first.external_id.clone());
        }
        Ok(Some(ProviderLookup::Search {
            external_id: first.external_id,
            evidence,
        }))
    }

    async fn fetch_detail(
        &self,
        source: &ScrapeSource<'_>,
        id: &str,
        last_error: &mut Option<String>,
    ) -> Option<MetadataResult> {
        match source
            .provider
            .get_metadata(id, self.media_type, Some(self.lang))
            .await
        {
            Ok(detail) => Some(detail),
            Err(AppError::NotFound(message)) => {
                debug!("{} has no metadata for {id}: {message}", source.name);
                None
            }
            Err(error) => {
                let error = sanitize_scrape_error(&error.to_string());
                warn!("{} get_metadata failed for {id}: {error}", source.name);
                *last_error = Some(format!("{} get_metadata failed: {error}", source.name));
                None
            }
        }
    }

    async fn resolve_providers(
        &mut self,
        sources: &[&ScrapeSource<'_>],
        year: Option<i32>,
        identity: &mut IdentityResolution,
        results: &mut Vec<(u32, MetadataResult)>,
        image_providers: &[&ScrapeSource<'_>],
    ) -> anyhow::Result<Option<ScrapeOutcome>> {
        if self.options.force_title_search {
            emby_db::repo::items::reset_provider_identity_for_version(self.pool, self.item_id)
                .await?;
        }
        let (fallback_name, fallback_year) =
            metadata_search_query_hint(self.name, year, self.media_path);
        let nfo = results.first().map(|(_, result)| result);
        let search_name = nfo
            .and_then(|result| result.title.as_ref())
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or(fallback_name);
        let search_year = nfo.and_then(|result| result.year).or(fallback_year);
        let mut last_error = None;
        let mut attempted_metadata_provider = false;
        for (index, source) in sources.iter().enumerate() {
            if !source.provider.supports(self.media_type)
                || matches!(source.name, "FanArt" | "Fanart" | "fanart.tv")
            {
                continue;
            }
            attempted_metadata_provider = true;
            let Some(lookup) = self
                .provider_lookup(source, identity, &search_name, search_year, &mut last_error)
                .await?
            else {
                continue;
            };

            // A search hit cannot bypass corroboration by attaching an existing
            // entity before its detail response has been checked.
            if self.allow_dedup_reuse
                && !identity.is_anchored()
                && let ProviderLookup::Search { evidence, .. } = &lookup
                && let Some(outcome) = self.reuse_by_ids(evidence).await?
            {
                return Ok(Some(outcome));
            }

            let Some(detail) = self
                .fetch_detail(source, lookup.external_id(), &mut last_error)
                .await
            else {
                continue;
            };
            if !identity.accept(&lookup, &detail) {
                warn!(
                    provider = source.name,
                    id = lookup.external_id(),
                    item_id = self.item_id,
                    "Ignoring unverified or conflicting provider identity"
                );
                continue;
            }
            let priority = metadata_result_priority(self.options, index, source.priority);
            results.push((priority, detail));
        }
        if results.is_empty() {
            if !attempted_metadata_provider
                && last_error.is_none()
                && !identity.replace_stored
                && !self.options.force_title_search
                && image_providers
                    .iter()
                    .any(|s| s.provider.posterizarr().is_some())
            {
                return self
                    .images_only(image_providers, last_error)
                    .await
                    .map(Some);
            }
            return self.no_metadata(last_error).await.map(Some);
        }
        Ok(None)
    }

    async fn images_only(
        &self,
        providers: &[&ScrapeSource<'_>],
        last_error: Option<String>,
    ) -> anyhow::Result<ScrapeOutcome> {
        let merged = MetadataResult {
            provider_ids: provider_ids_json_to_map(&self.row.provider_ids),
            ..Default::default()
        };
        let language = self
            .options
            .preferred_image_language
            .as_deref()
            .unwrap_or(self.lang);
        let result = refresh_artwork(
            self,
            self.item_id,
            self.row.entity_id,
            providers,
            language,
            &merged,
        )
        .await?;
        if !result.changed && !result.dispatch {
            return match last_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(ScrapeOutcome::NoMatch),
            };
        }
        Ok(ScrapeOutcome::Updated {
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            posterizarr_dispatch_needed: result.dispatch,
        })
    }

    async fn no_metadata(
        &self,
        last_provider_error: Option<String>,
    ) -> anyhow::Result<ScrapeOutcome> {
        let name = self.name;
        // Without a trusted provider identity there is no safe way to join a
        // newly found file to another work. Local artwork can still be stored
        // against its provisional entity, while existing metadata & artwork
        // remain untouched even during forced refreshes.
        let artwork = self.load_local_artwork(self.item_id).await?;
        debug!("No metadata found for '{}'", name);
        if !artwork.added {
            return match last_provider_error {
                Some(error) => Err(anyhow::anyhow!(error)),
                None => Ok(ScrapeOutcome::NoMatch),
            };
        }
        info!("Imported local images for '{}'", name);
        Ok(ScrapeOutcome::Updated {
            tmdb_collection_id: None,
            posterizarr_dispatch_needed: false,
            tmdb_collection_name: None,
        })
    }
}

/// 完整刮削流程，支持多刮削源、NFO 读写与图片下载。
///
/// - `providers`: 按优先级排列的刮削源列表（priority 越小越优先）
/// - `media_path`: 本地条目文件路径（用于读写 NFO、本地图片匹配）
#[allow(clippy::too_many_arguments)]
pub async fn scrape_item_full(
    pool: &PgPool,
    item_id: i64,
    name: &str,
    year: Option<i32>,
    item_type: &str,
    providers: &[ScrapeSource<'_>],
    media_path: Option<&Path>,
    nfo_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    cache_dir: &Path,
    language: Option<&str>,
    proxy_url: Option<&str>,
    options: &ScrapeOptions,
) -> anyhow::Result<ScrapeOutcome> {
    // Merging a duplicate synthetic series or season deletes the original
    // version. Persist the outcome against the surviving hierarchy version.
    let mut version_id = item_id;
    let result = scrape_version(
        pool,
        &mut version_id,
        name,
        year,
        item_type,
        providers,
        media_path,
        nfo_path,
        local_image_paths,
        cache_dir,
        language,
        proxy_url,
        options,
    )
    .await;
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
    result
}

#[allow(clippy::too_many_arguments)]
async fn scrape_version(
    pool: &PgPool,
    version_id: &mut i64,
    name: &str,
    year: Option<i32>,
    item_type: &str,
    providers: &[ScrapeSource<'_>],
    media_path: Option<&Path>,
    nfo_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    cache_dir: &Path,
    language: Option<&str>,
    proxy_url: Option<&str>,
    options: &ScrapeOptions,
) -> anyhow::Result<ScrapeOutcome> {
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

    let lang = language.unwrap_or("zh-CN");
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
    let dispatch = if merged.lock_data || field_locked(&merged.locked_fields, "Images") {
        false
    } else {
        refresh_artwork(
            session,
            item_id,
            existing_row.entity_id,
            image_providers,
            image_lang,
            merged,
        )
        .await?
        .dispatch
    };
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

async fn finish_collection(
    session: &ScrapeSession<'_>,
    library_id: i64,
    image_lang: &str,
    update: MediaItemUpdate,
    posterizarr_dispatch_needed: bool,
) -> ScrapeOutcome {
    let pool = session.pool;
    let options = session.options;
    // ── Step 7: 电影自动合集（ImportCollections + MinCollectionItems）──
    let touched_collection_id = update.tmdb_collection_id;
    let touched_collection_name = update.tmdb_collection_name;
    if session.item_type == "Movie"
        && update.is_locked != Some(true)
        && options.import_collections
        && !options.defer_collection_sync
        && let Some(collection_tmdb_id) = touched_collection_id.as_deref()
        && let Err(error) = sync_library_tmdb_collection(
            pool,
            library_id,
            collection_tmdb_id,
            touched_collection_name.as_deref(),
            options.min_collection_items,
            session.cache_dir,
            session.lang,
            image_lang,
            session.proxy_url,
            session.collection_provider,
        )
        .await
    {
        warn!(
            collection_tmdb_id,
            "Failed to sync automatic TMDB collection for '{}': {error}", session.name
        );
    }

    ScrapeOutcome::Updated {
        tmdb_collection_id: touched_collection_id,
        posterizarr_dispatch_needed,
        tmdb_collection_name: touched_collection_name,
    }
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

fn dispatch_on_miss(kind: &str, replace_images: bool) -> bool {
    kind == "Primary" || (replace_images && kind == "Backdrop")
}

struct ArtworkResult {
    changed: bool,
    dispatch: bool,
}

async fn asset_ids(
    session: &ScrapeSession<'_>,
    merged: &MetadataResult,
) -> anyhow::Result<AssetIds> {
    let row = session.row;
    let (season, episode) = match session.media_type {
        MediaType::Episode => (row.parent_index_number, row.index_number),
        MediaType::Season => (row.index_number, None),
        _ => (None, None),
    };
    let parent;
    let ids = if matches!(session.media_type, MediaType::Season | MediaType::Episode) {
        let Some(series) = row.series_id else {
            return Ok(AssetIds::default());
        };
        let value =
            emby_db::repo::items::get_provider_ids_for_version(session.pool, series).await?;
        parent = provider_ids_json_to_map(&value.unwrap_or_default());
        &parent
    } else {
        &merged.provider_ids
    };
    let number = |name: &str| {
        ids.get(name)
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
    };
    Ok(AssetIds {
        tmdb: number("Tmdb"),
        tvdb: number("Tvdb"),
        season,
        episode,
    })
}

async fn refresh_artwork(
    session: &ScrapeSession<'_>,
    item_id: i64,
    image_entity_id: i64,
    image_providers: &[&ScrapeSource<'_>],
    image_lang: &str,
    merged: &MetadataResult,
) -> anyhow::Result<ArtworkResult> {
    let pool = session.pool;
    let media_type = session.media_type;
    let options = session.options;
    // Metadata-only refreshes preserve cached artwork. For `replace_images`,
    // keep the existing DB rows intact until fresh artwork downloads succeed so
    // an upstream failure never leaves the item without posters or backdrops.
    let local = if options.replace_images {
        LocalArtwork::default()
    } else {
        session.load_local_artwork(item_id).await?
    };
    let mut result = ArtworkResult {
        changed: local.added,
        dispatch: false,
    };
    let mut artwork = ArtworkRefresh {
        changed: false,
        tags: local.tags,
        backdrops: local.backdrops,
        downloaded: HashSet::new(),
        staged: Vec::new(),
        client: build_http_client(session.proxy_url)?,
        entity_id: image_entity_id,
    };
    for src in image_providers {
        if image_requirements_satisfied(&artwork.tags, &artwork.backdrops, options) {
            break;
        }
        if let Some(fetcher) = src.provider.posterizarr() {
            result.dispatch |= artwork.fill_posterizarr(session, fetcher, merged).await?;
            continue;
        }
        if src.name == "TheMovieDb"
            && media_type == MediaType::Episode
            && artwork
                .fill_episode_still(session, merged, image_lang)
                .await
        {
            continue;
        }
        let Some(ext_id) = image_external_id(pool, item_id, media_type, src.name, merged).await?
        else {
            continue;
        };
        let images = match src.provider.get_images(&ext_id, media_type).await {
            Ok(images) => images,
            Err(AppError::NotFound(message)) => {
                debug!("{} has no images for {ext_id}: {message}", src.name);
                continue;
            }
            Err(error) => {
                warn!("{} get_images failed for {ext_id}: {error}", src.name);
                continue;
            }
        };
        artwork.fill(session, &images, image_lang).await;
    }

    result.changed |= artwork.changed;
    artwork.commit(pool, session.cache_dir).await?;
    Ok(result)
}

struct ArtworkRefresh {
    changed: bool,
    tags: HashMap<String, String>,
    backdrops: Vec<String>,
    downloaded: HashSet<String>,
    staged: Vec<StagedImage>,
    client: reqwest::Client,
    entity_id: i64,
}

struct ArtworkDownload<'a> {
    kind: &'static str,
    candidates: Vec<&'a RemoteImageResult>,
    limit: usize,
    min_width: u32,
}

impl<'a> ArtworkDownload<'a> {
    async fn fetch(
        self,
        client: &reqwest::Client,
        cache_dir: &Path,
        existing_backdrops: &[String],
    ) -> Vec<(&'static str, StoredImageBlob, &'a RemoteImageResult)> {
        let mut found = Vec::new();
        let mut tags = HashSet::new();
        for image in self.candidates {
            let stored = match download_image(client, &image.url, cache_dir).await {
                Ok(blob) => blob,
                Err(error) => {
                    warn!(kind = self.kind, %error, "Artwork download failed");
                    continue;
                }
            };
            if stored.width.is_some_and(|width| width < self.min_width) {
                continue;
            }
            if self.kind == "Backdrop"
                && (existing_backdrops.contains(&stored.tag) || !tags.insert(stored.tag.clone()))
            {
                continue;
            }
            found.push((self.kind, stored, image));
            if found.len() == self.limit {
                break;
            }
        }
        found
    }
}

impl ArtworkRefresh {
    async fn fill_posterizarr(
        &mut self,
        session: &ScrapeSession<'_>,
        fetcher: &PosterizarrImageFetcher,
        merged: &MetadataResult,
    ) -> anyhow::Result<bool> {
        let opts = session.options;
        let primary = opts.image_limit("Primary") > 0 && !self.tags.contains_key("Primary");
        let backdrop = opts.image_limit("Backdrop") > 0
            && self.backdrops.is_empty()
            && matches!(session.media_type, MediaType::Movie | MediaType::Series);
        if !primary && !backdrop {
            return Ok(false);
        }
        let ids = asset_ids(session, merged).await?;
        if ids.tmdb.is_none() && ids.tvdb.is_none() {
            return Ok(false);
        }
        let mut dispatch = false;
        for (kind, wanted) in [("Primary", primary), ("Backdrop", backdrop)] {
            if !wanted {
                continue;
            }
            match fetcher
                .fetch_existing_asset(session.media_type, kind, &ids, opts.library_name.as_deref())
                .await
            {
                PosterizarrFetchResult::Miss => {
                    dispatch |= dispatch_on_miss(kind, opts.replace_images)
                }
                PosterizarrFetchResult::Error(error) => {
                    debug!(%error, kind, "Posterizarr unavailable")
                }
                PosterizarrFetchResult::Hit {
                    bytes,
                    content_type,
                } => {
                    self.store_asset(session, kind, &bytes, content_type).await;
                }
            }
        }
        Ok(dispatch)
    }

    async fn store_asset(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        bytes: &[u8],
        content_type: &str,
    ) {
        let Ok((width, height)) = crate::images::read_image_dimensions_with_limits(bytes) else {
            warn!(kind, "Posterizarr returned invalid image dimensions");
            return;
        };
        if width < session.options.image_min_width(kind) {
            return;
        }
        let Ok(mut stored) =
            crate::images::store_image_blob(session.cache_dir, bytes, Some(content_type), None)
                .await
        else {
            warn!(kind, "Cannot store Posterizarr image");
            return;
        };
        stored.width = Some(width);
        stored.height = Some(height);
        self.record(session, kind, stored, None).await;
    }

    async fn commit(self, pool: &PgPool, cache_dir: &Path) -> anyhow::Result<()> {
        if self.staged.is_empty() {
            return Ok(());
        }
        let removed_paths =
            emby_db::repo::images::replace_entity_images(pool, self.entity_id, &self.staged)
                .await?;
        if let Err(error) =
            crate::images::remove_unreferenced_image_paths(pool, cache_dir, &removed_paths).await
        {
            warn!(%error, "Cannot remove replaced item artwork after commit");
        }
        Ok(())
    }

    // TMDB episode artwork consists of stills. Try the season payload first
    // and request the full still list only when the primary slot remains empty.
    async fn fill_episode_still(
        &mut self,
        session: &ScrapeSession<'_>,
        merged: &MetadataResult,
        language: &str,
    ) -> bool {
        if session.options.image_limit("Primary") == 0 || self.tags.contains_key("Primary") {
            return true;
        }
        let Some(url) = &merged.primary_image_url else {
            return false;
        };
        let still = RemoteImageResult {
            url: url.clone(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: None,
            height: None,
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: None,
            vote_count: None,
        };
        self.fill(session, &[still], language).await;
        self.tags.contains_key("Primary")
    }

    fn plan<'a>(
        &mut self,
        images: &'a [RemoteImageResult],
        language: &str,
        options: &ScrapeOptions,
    ) -> Vec<ArtworkDownload<'a>> {
        let mut downloads = Vec::new();
        for kind in [
            "Primary", "Logo", "Thumb", "Banner", "Disc", "Art", "Backdrop",
        ] {
            let limit = if kind == "Backdrop" {
                options
                    .image_limit(kind)
                    .saturating_sub(self.backdrops.len())
            } else {
                usize::from(options.image_limit(kind) > 0 && !self.tags.contains_key(kind))
            };
            if limit == 0 {
                continue;
            }
            let min_width = options.image_min_width(kind);
            let mut candidates = ranked_remote_images(images, kind, language, min_width);
            let mut seen = HashSet::new();
            candidates.retain(|&image| seen.insert(image.url.as_str()));
            if kind == "Backdrop" {
                candidates.retain(|image| self.downloaded.insert(image.url.clone()));
            } else {
                candidates.truncate(4);
            }
            if !candidates.is_empty() {
                downloads.push(ArtworkDownload {
                    kind,
                    candidates,
                    limit,
                    min_width,
                });
            }
        }
        downloads
    }

    async fn fill(
        &mut self,
        session: &ScrapeSession<'_>,
        images: &[RemoteImageResult],
        language: &str,
    ) {
        let plans = self.plan(images, language, session.options);
        let mut downloads = Vec::with_capacity(plans.len());
        for plan in plans {
            downloads.push(plan.fetch(&self.client, session.cache_dir, &self.backdrops));
        }
        // Buffered polls four independent types concurrently and emits them
        // in plan order. Workers only produce validated, content-addressed blobs.
        let batches = stream::iter(downloads)
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        for (kind, stored, image) in batches.into_iter().flatten() {
            self.record(session, kind, stored, Some(image)).await;
        }
    }

    async fn record(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        stored: StoredImageBlob,
        image: Option<&RemoteImageResult>,
    ) {
        let backdrop = kind == "Backdrop";
        if backdrop && self.backdrops.contains(&stored.tag) {
            return;
        }
        let index = if backdrop {
            i32::try_from(self.backdrops.len()).unwrap_or(0)
        } else {
            0
        };
        if !self
            .commit_remote_image(session, kind, index, &stored, image)
            .await
        {
            return;
        }
        self.changed = true;
        if backdrop {
            self.backdrops.push(stored.tag);
        } else {
            self.tags.insert(kind.to_string(), stored.tag);
        }
    }

    async fn commit_remote_image(
        &mut self,
        session: &ScrapeSession<'_>,
        kind: &str,
        index: i32,
        stored: &StoredImageBlob,
        remote: Option<&RemoteImageResult>,
    ) -> bool {
        let options = session.options;
        if options.save_artwork_into_media_folders {
            save_local_artwork_copy(
                session.media_path,
                session.item_type,
                kind,
                index,
                &stored.path,
                &stored.format,
                options.replace_images,
            )
            .await;
        }
        if options.replace_images {
            self.staged.push(stage_image(kind, index, stored, remote));
            return true;
        }
        if let Err(error) = upsert_owned_image(
            session.pool,
            "Entity",
            self.entity_id,
            kind,
            index,
            &stored.path,
            &stored.tag,
            stored
                .width
                .or_else(|| remote.and_then(|image| image.width)),
            stored
                .height
                .or_else(|| remote.and_then(|image| image.height)),
        )
        .await
        {
            warn!("Failed to store {kind} for '{}': {error}", session.name);
            return false;
        }
        true
    }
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

// ── 辅助函数 ──────────────────────────────────────────────────────────

async fn materialize_people(
    pool: &PgPool,
    item_id: i64,
    metadata: &MetadataResult,
    sources: &[&ScrapeSource<'_>],
    cache_dir: &Path,
    language: &str,
    proxy_url: Option<&str>,
) {
    let people = persist_person_stubs(pool, item_id, metadata).await;
    if metadata.lock_data
        || field_locked(&metadata.locked_fields, "Cast")
        || !people
            .values()
            .any(|person| person.provider_ids.contains_key("Tmdb"))
    {
        return;
    }
    let Some(provider) = sources
        .iter()
        .filter(|source| source.provider.supports(MediaType::Person))
        .find_map(|source| source.provider.tmdb_collection_provider())
    else {
        return;
    };
    let client = match build_http_client(proxy_url) {
        Ok(client) => client,
        Err(error) => {
            warn!(%error, "Cannot build HTTP client for person metadata");
            return;
        }
    };
    let batch = ActorBatch {
        pool: pool.clone(),
        item_id,
        provider: provider.clone(),
        client,
        cache_dir: cache_dir.to_path_buf(),
        language: language.to_owned(),
    };
    ActorEnrichmentQueue::global().enqueue(batch, people).await;
}

async fn persist_person_stubs(
    pool: &PgPool,
    item_id: i64,
    metadata: &MetadataResult,
) -> HashMap<String, PersonInfo> {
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
        unique_people
            .entry(person_id(person))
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
            return HashMap::new();
        }
    };
    if let Err(error) = emby_db::repo::people::cache_item_person_projection(pool, item_id).await {
        warn!(%error, "Cannot update person wire-ID cache");
    }
    let persisted: HashSet<_> = rows.into_iter().map(|row| row.identity_key).collect();
    unique_people.retain(|key, _| persisted.contains(key));
    unique_people
}

async fn refresh_person(
    pool: &PgPool,
    tmdb_source: &crate::tmdb::TmdbProvider,
    client: &reqwest::Client,
    cache_dir: &Path,
    language: &str,
    observed: PortraitSnapshot,
    credit: PersonInfo,
) {
    let Some(tmdb_id) = credit.provider_ids.get("Tmdb") else {
        return;
    };
    let detail = match tmdb_source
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
        Some(url) => match download_image(client, url, cache_dir).await {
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
    let provider_ids =
        serde_json::to_value(&detail.provider_ids).unwrap_or_else(|_| serde_json::json!({}));
    let external_urls = person_external_urls(&detail.provider_ids);
    let premiere_date = parse_metadata_date(detail.premiere_date.as_deref());
    let production_locations = serde_json::json!(detail.production_locations);
    let refresh = PersonMetadataRefresh {
        name: detail.title.as_deref().unwrap_or(&credit.name),
        overview: detail.overview.as_deref(),
        provider_ids: &provider_ids,
        external_urls: &external_urls,
        premiere_date,
        production_locations: &production_locations,
        image_url: image_url.as_deref(),
        image_path: image.0.as_deref(),
        primary_image_tag: image.1.as_deref(),
    };
    if let Err(error) = complete_claimed_metadata_refresh(pool, &observed, refresh).await {
        warn!(%error, person = %credit.name, "Cannot store person metadata");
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

fn ordered_metadata_sources<'a>(
    providers: &'a [ScrapeSource<'a>],
    options: &ScrapeOptions,
    lock_data: bool,
) -> Vec<&'a ScrapeSource<'a>> {
    let mut sources = order_sources(
        providers,
        &options.metadata_fetcher_order,
        !options.metadata_fetchers_configured,
    );
    sources.retain(|s| !lock_data && s.provider.posterizarr().is_none());
    if !options.metadata_fetchers_configured {
        sources.retain(|item| !fetcher_matches("Bangumi", item.name));
    }
    sources
}

fn ordered_images<'a>(
    providers: &'a [ScrapeSource<'a>],
    options: &ScrapeOptions,
) -> Vec<&'a ScrapeSource<'a>> {
    let mut sources = order_sources(
        providers,
        &options.image_fetcher_order,
        !options.image_fetchers_configured,
    );
    if !options.image_fetchers_configured {
        sources.retain(|item| {
            !fetcher_matches("Posterizarr", item.name) && !fetcher_matches("Bangumi", item.name)
        });
    }
    sources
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
                .find(|p| fetcher_matches(p.name, fetcher_name))
        })
        .collect()
}

fn metadata_result_priority(
    options: &ScrapeOptions,
    source_index: usize,
    fallback_priority: u32,
) -> u32 {
    if options.metadata_fetchers_configured {
        source_index as u32 + 1
    } else {
        fallback_priority
    }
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

fn fetcher_matches(provider_name: &str, configured_name: &str) -> bool {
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
        || provider_name == "Bangumi"
            && matches!(
                configured_name.to_ascii_lowercase().as_str(),
                "bangumi" | "bgm" | "bgm.tv"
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
    let stripped = strip_provider_id_tags(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    let mut cut_at = trimmed.len();
    let mut parsed_year = None;
    if let Some((start, _, year)) = last_year_marker(trimmed)
        && start > 0
    {
        cut_at = start;
        parsed_year = Some(year);
    }
    if let Some(episode_at) = episode_marker_start(&trimmed[..cut_at]) {
        cut_at = cut_at.min(episode_at);
    }

    let cleaned = clean_release_title(&trimmed[..cut_at]);
    let title = cleaned.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '.' | '_' | '-' | '(' | ')' | '[' | ']' | '{' | '}' | '：' | ':'
            )
    });
    (title.to_owned(), parsed_year)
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
        let bracketed = start > 0 && matches!(bytes[start - 1], b'(' | b'[' | b'{');
        if !(is_release_year(year) || bracketed && (1900..=2099).contains(&year)) {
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
    x_episode_marker(value).map(|(range, _, _)| range.start)
}

/// 把 NfoMetadata 转换为 MetadataResult
fn nfo_to_metadata_result(nfo: NfoMetadata) -> MetadataResult {
    let actors: Vec<PersonInfo> = nfo
        .actors
        .iter()
        .map(|a| PersonInfo {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
            image_url: a.thumb.clone(),
            provider_ids: a.provider_ids.clone(),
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
        lock_data: nfo.lock_data,
        locked_fields: nfo.locked_fields,
        collection_id: nfo.collection_tmdb_id,
        collection_name: nfo.collection_name,
        production_locations: nfo.countries,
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

/// 从合并后的 MetadataResult 构建 NfoWriteData
fn build_nfo_data(meta: &MetadataResult, item_type: &str) -> NfoWriteData {
    let actors: Vec<NfoWriteActor> = meta
        .actors
        .iter()
        .map(|a| NfoWriteActor {
            name: a.name.clone(),
            role: a.role.clone(),
            order: a.order,
            thumb: a.image_url.clone(),
            provider_ids: a.provider_ids.clone(),
        })
        .collect();

    NfoWriteData {
        item_type: match item_type {
            "Series" => "tvshow".into(),
            "Season" => "season".into(),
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
        countries: meta.production_locations.clone(),
        collection_name: meta.collection_name.clone(),
        collection_tmdb_id: meta.collection_id.clone(),
        directors: meta.directors.iter().map(|d| d.name.clone()).collect(),
        writers: meta.writers.iter().map(|w| w.name.clone()).collect(),
        actors,
        premiered: meta.premiere_date.clone(),
        status: meta.status.clone(),
        tmdb_id: meta.provider_ids.get("Tmdb").cloned(),
        imdb_id: meta.provider_ids.get("Imdb").cloned(),
        tvdb_id: meta.provider_ids.get("Tvdb").cloned(),
        bangumi_id: meta.provider_ids.get("Bangumi").cloned(),
        season: meta.season_number,
        episode: meta.episode_number,
    }
}

/// 构建带代理的 HTTP client（用于图片下载）
fn build_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    shared_http_client(proxy_url, std::time::Duration::from_secs(60))
        .map_err(|error| anyhow::anyhow!("Build HTTP client failed: {error}"))
}

fn people_json(metadata: &MetadataResult) -> serde_json::Value {
    let mut credits = Vec::with_capacity(
        metadata.actors.len() + metadata.directors.len() + metadata.writers.len(),
    );
    for (kind, people) in [
        ("Actor", &metadata.actors),
        ("Director", &metadata.directors),
        ("Writer", &metadata.writers),
    ] {
        for person in people {
            let role = if kind == "Director" {
                Some("Director")
            } else {
                person.role.as_deref()
            };
            let mut credit = serde_json::json!({
                "Name": person.name,
                "Id": person_id(person),
                "Role": role,
                "Type": kind,
            });
            if kind == "Actor" {
                credit["SortOrder"] = serde_json::json!(person.order);
            }
            let primary_image_tag = person.image_url.as_deref().map(stable_tag);
            credit["PrimaryImageTag"] = serde_json::json!(primary_image_tag);
            credit["ImageUrl"] = serde_json::json!(person.image_url);
            credit["ProviderIds"] = serde_json::json!(person.provider_ids);
            credits.push(credit);
        }
    }
    serde_json::Value::Array(credits)
}

fn person_id(person: &PersonInfo) -> String {
    provider_id(&person.provider_ids, "Tmdb")
        .map(|id| format!("tmdb-person-{id}"))
        .or_else(|| {
            provider_id(&person.provider_ids, "TvdbPerson")
                .or_else(|| provider_id(&person.provider_ids, "Tvdb"))
                .map(|id| format!("tvdb-person-{id}"))
        })
        .or_else(|| {
            provider_id(&person.provider_ids, "Bangumi").map(|id| format!("bangumi-person-{id}"))
        })
        .unwrap_or_else(|| format!("person-{}", stable_tag(&person.name.trim().to_lowercase())))
}

fn stable_tag(value: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[allow(clippy::too_many_arguments)]
async fn apply_local_images(
    pool: &PgPool,
    item_id: i64,
    media_type: MediaType,
    media_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    replace_local_image_paths: &[PathBuf],
    image_tags: &mut HashMap<String, String>,
    backdrop_tags: &mut Vec<String>,
) -> bool {
    if local_image_paths.is_empty() {
        return false;
    }
    let entity_id = match entity_id_for_version(pool, item_id).await {
        Ok(Some(entity_id)) => entity_id,
        Ok(None) => {
            warn!(%item_id, "Cannot attach local images to a missing media version");
            return false;
        }
        Err(error) => {
            warn!(%error, %item_id, "Cannot resolve local image owner");
            return false;
        }
    };
    let mut changed = false;
    for path in local_image_paths {
        let Some(image_type) = local_image_type(media_type, media_path, path) else {
            continue;
        };
        let replace_slot = replace_local_image_paths.iter().any(|p| p == path);
        let backdrop = image_type == "Backdrop";
        let existing_tag = if backdrop {
            backdrop_tags.first().map(String::as_str)
        } else {
            image_tags.get(image_type).map(String::as_str)
        };
        if !replace_slot && existing_tag.is_some() {
            continue;
        }
        let tag = compute_tag(path).await;
        if replace_slot && existing_tag == Some(tag.as_str()) {
            // File content hash is unchanged (e.g. mtime-only touch); skip DB write.
            continue;
        }
        let upsert_result = if replace_slot && backdrop {
            upsert_owned_image_at_index(
                pool,
                "Entity",
                entity_id,
                image_type,
                Some(0),
                path,
                &tag,
                None,
                None,
            )
            .await
        } else {
            upsert_owned_image(
                pool, "Entity", entity_id, image_type, 0, path, &tag, None, None,
            )
            .await
        };
        if let Err(error) = upsert_result {
            warn!("Failed to store local {image_type} image for item {item_id}: {error}");
            continue;
        }
        if backdrop {
            if backdrop_tags.is_empty() {
                backdrop_tags.push(tag);
            } else {
                backdrop_tags[0] = tag;
            }
        } else {
            image_tags.insert(image_type.to_string(), tag);
        }
        changed = true;
    }
    changed
}

pub fn local_image_type(
    media_type: MediaType,
    media_path: Option<&Path>,
    image_path: &Path,
) -> Option<&'static str> {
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
        let image_type = named_image_type(suffix);
        if media_type == MediaType::Episode && image_type == Some("Thumb") {
            return Some("Primary");
        }
        return image_type;
    }
    named_image_type(&stem)
}

fn named_image_type(stem: &str) -> Option<&'static str> {
    if stem.starts_with("season") && stem.ends_with("-poster") {
        return Some("Primary");
    }
    let base = stem
        .trim_end_matches(|character: char| character.is_ascii_digit())
        .trim_end_matches(['-', '_', '.']);
    match base {
        "poster" | "folder" | "cover" | "tvshow" | "season" | "show" | "movie" | "default" => {
            Some("Primary")
        }
        "fanart" | "backdrop" | "background" | "extrafanart" => Some("Backdrop"),
        "logo" | "clearlogo" => Some("Logo"),
        "thumb" | "thumbnail" | "landscape" => Some("Thumb"),
        "banner" => Some("Banner"),
        "disc" | "discart" | "cdart" => Some("Disc"),
        "art" | "clearart" => Some("Art"),
        _ => None,
    }
}

async fn image_external_id(
    pool: &PgPool,
    item_id: i64,
    media_type: MediaType,
    provider_name: &str,
    merged: &MetadataResult,
) -> anyhow::Result<Option<String>> {
    let id = match provider_name {
        "TheMovieDb" => match media_type {
            MediaType::Season | MediaType::Episode => {
                hierarchy_provider_key(pool, item_id, media_type, "Tmdb").await?
            }
            _ => merged.provider_ids.get("Tmdb").cloned(),
        },
        "TheTvDb" => match media_type {
            MediaType::Person => None,
            MediaType::Season | MediaType::Episode if !merged.provider_ids.contains_key("Tvdb") => {
                hierarchy_provider_key(pool, item_id, media_type, "Tvdb").await?
            }
            _ => merged.provider_ids.get("Tvdb").cloned(),
        },
        "FanArt" | "Fanart" | "fanart.tv" => match media_type {
            MediaType::Movie => merged.provider_ids.get("Tmdb").cloned(),
            MediaType::Series => merged.provider_ids.get("Tvdb").cloned(),
            MediaType::Season | MediaType::Episode => {
                hierarchy_provider_key(pool, item_id, media_type, "Tvdb").await?
            }
            MediaType::Person => None,
        },
        "Bangumi" => match media_type {
            MediaType::Movie | MediaType::Series => merged.provider_ids.get("Bangumi").cloned(),
            MediaType::Season => {
                if let Some(id) = merged.provider_ids.get("Bangumi") {
                    Some(id.clone())
                } else {
                    hierarchy_provider_key(pool, item_id, media_type, "Bangumi").await?
                }
            }
            MediaType::Episode | MediaType::Person => None,
        },
        _ => None,
    };
    Ok(id)
}

pub fn image_requirements_satisfied(
    image_tags: &HashMap<String, String>,
    backdrop_tags: &[String],
    options: &ScrapeOptions,
) -> bool {
    let single_types_satisfied = ["Primary", "Logo", "Thumb", "Banner", "Disc", "Art"]
        .iter()
        .all(|image_type| {
            options.image_limit(image_type) == 0 || image_tags.contains_key(*image_type)
        });
    single_types_satisfied && backdrop_tags.len() >= options.image_limit("Backdrop")
}

async fn existing_image_tags(
    pool: &PgPool,
    item_id: i64,
) -> anyhow::Result<(HashMap<String, String>, Vec<String>)> {
    let Some((image_tags, backdrop_tags)) =
        emby_db::repo::images::get_entity_image_tags(pool, item_id).await?
    else {
        return Ok((HashMap::new(), Vec::new()));
    };
    let parsed_image_tags = if image_tags.is_null() {
        HashMap::new()
    } else {
        serde_json::from_value(image_tags).map_err(|error| {
            anyhow::anyhow!(
                "Corrupt image_tags JSONB for item {item_id}; aborting scrape to avoid wiping existing artwork: {error}"
            )
        })?
    };
    let parsed_backdrop_tags = if backdrop_tags.is_null() {
        Vec::new()
    } else {
        serde_json::from_value(backdrop_tags).map_err(|error| {
            anyhow::anyhow!(
                "Corrupt backdrop_image_tags JSONB for item {item_id}; aborting scrape to avoid wiping existing backdrops: {error}"
            )
        })?
    };
    Ok((parsed_image_tags, parsed_backdrop_tags))
}

fn best_remote_image<'a>(
    images: &'a [RemoteImageResult],
    image_type: &str,
    language: &str,
    min_width: u32,
) -> Option<&'a RemoteImageResult> {
    ranked_remote_images(images, image_type, language, min_width)
        .into_iter()
        .next()
}

fn ranked_remote_images<'a>(
    images: &'a [RemoteImageResult],
    image_type: &str,
    language: &str,
    min_width: u32,
) -> Vec<&'a RemoteImageResult> {
    let mut matching: Vec<&RemoteImageResult> = images
        .iter()
        .filter(|img| img.image_type.eq_ignore_ascii_case(image_type))
        .filter(|img| min_width == 0 || img.width.is_none_or(|width| width >= min_width))
        .collect();
    matching.sort_by(|a, b| {
        remote_image_score(b, image_type, language)
            .partial_cmp(&remote_image_score(a, image_type, language))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    matching
}

fn remote_image_score(image: &RemoteImageResult, image_type: &str, language: &str) -> f64 {
    let backdrop = image_type.eq_ignore_ascii_case("Backdrop");
    let preferred = language.trim();
    let base = preferred.split('-').next().unwrap_or(preferred);
    let textless = preferred.eq_ignore_ascii_case("none");
    let language_score = match image.language.as_deref() {
        None if backdrop || textless => 1000.0,
        None => 100.0,
        Some(lang) if !textless && lang.eq_ignore_ascii_case(preferred) => {
            if backdrop {
                200.0
            } else {
                1000.0
            }
        }
        Some(lang) if !textless && lang.eq_ignore_ascii_case(base) => {
            if backdrop {
                150.0
            } else {
                900.0
            }
        }
        Some(lang) if lang.eq_ignore_ascii_case("en") => 50.0,
        _ => 0.0,
    };
    let confidence = image.vote_count.map_or(1.0, |count| {
        let votes = f64::from(count);
        votes / (votes + 10.0)
    });
    let quality = image.rating.unwrap_or_default().clamp(0.0, 10.0) * confidence;
    let width = f64::from(image.width.unwrap_or_default().min(3840)) / 10_000.0;
    language_score + quality + width
}

fn local_artwork_destination(
    media_path: &Path,
    item_type: &str,
    image_type: &str,
    image_index: i32,
    format: &str,
    is_directory: bool,
    shared_movie_folder: bool,
) -> Option<PathBuf> {
    let ext = format.trim().trim_start_matches('.');
    let ext = if ext.is_empty() { "jpg" } else { ext };
    if item_type.eq_ignore_ascii_case("Episode") {
        let parent = media_path.parent()?;
        if image_type.eq_ignore_ascii_case("Primary") {
            let stem = media_path.file_stem()?.to_str()?;
            return Some(parent.join(format!("{stem}-thumb.{ext}")));
        }
        return None;
    }
    let is_folder_target = is_directory
        || item_type.eq_ignore_ascii_case("Series")
        || item_type.eq_ignore_ascii_case("Season");
    let target_dir = if is_folder_target {
        media_path
    } else {
        media_path.parent()?
    };
    let base_name = match image_type {
        "Primary" => format!("poster.{ext}"),
        "Backdrop" => {
            if image_index <= 0 {
                format!("fanart.{ext}")
            } else {
                format!("fanart{image_index}.{ext}")
            }
        }
        "Logo" => format!("clearlogo.{ext}"),
        "Thumb" => format!("landscape.{ext}"),
        "Banner" => format!("banner.{ext}"),
        "Disc" => format!("disc.{ext}"),
        "Art" => format!("clearart.{ext}"),
        _ => return None,
    };
    let file_name = if !is_folder_target && shared_movie_folder {
        let stem = media_path.file_stem()?.to_str()?;
        format!("{stem}-{base_name}")
    } else {
        base_name
    };
    Some(target_dir.join(file_name))
}

async fn parent_has_multiple_videos(media_path: &Path) -> bool {
    let Some(parent) = media_path.parent() else {
        return false;
    };
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return false;
    };
    let mut video_count = 0usize;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if emby_scanner::formats::is_media_file(&entry.path()) {
            video_count += 1;
            if video_count >= 2 {
                return true;
            }
        }
    }
    false
}

async fn save_local_artwork_copy(
    media_path: Option<&Path>,
    item_type: &str,
    image_type: &str,
    image_index: i32,
    blob_path: &Path,
    format: &str,
    overwrite: bool,
) {
    let Some(media_path) = media_path else {
        return;
    };
    let is_directory = tokio::fs::metadata(media_path)
        .await
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let shared_movie_folder = if !is_directory
        && !item_type.eq_ignore_ascii_case("Series")
        && !item_type.eq_ignore_ascii_case("Season")
        && !item_type.eq_ignore_ascii_case("Episode")
    {
        parent_has_multiple_videos(media_path).await
    } else {
        false
    };
    let Some(dest) = local_artwork_destination(
        media_path,
        item_type,
        image_type,
        image_index,
        format,
        is_directory,
        shared_movie_folder,
    ) else {
        return;
    };
    if !overwrite && tokio::fs::try_exists(&dest).await.unwrap_or(false) {
        return;
    }
    let bytes = match tokio::fs::read(blob_path).await {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(
                src = %blob_path.display(),
                %error,
                "Cannot read cached artwork blob for local folder export"
            );
            return;
        }
    };
    write_artwork_copy(&dest, &bytes, overwrite).await;
}

async fn record_artwork_self_write(dest: &Path, bytes: &[u8]) {
    emby_scanner::record_recent_linlang_write(dest, bytes);
    if let Ok(Ok(canonical)) = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        tokio::fs::canonicalize(dest),
    )
    .await
        && canonical != dest
    {
        emby_scanner::record_recent_linlang_write(&canonical, bytes);
    }
}

async fn fallback_create_new_artwork(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await
    {
        Ok(mut file) => {
            let write_result = async {
                file.write_all(bytes).await?;
                file.flush().await
            }
            .await;
            drop(file);
            match write_result {
                Ok(()) => {
                    record_artwork_self_write(dest, bytes).await;
                    Ok(())
                }
                Err(error) => {
                    emby_scanner::remove_recent_linlang_write(dest);
                    let _ = tokio::fs::remove_file(dest).await;
                    Err(error)
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => {
            emby_scanner::remove_recent_linlang_write(dest);
            Err(error)
        }
    }
}

async fn write_artwork_copy_no_clobber(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    if tokio::fs::try_exists(dest).await.unwrap_or(false) {
        return Ok(());
    }
    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("artwork");
    let temp_path = dest.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let stage_result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    if let Err(error) = stage_result {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(error);
    }

    emby_scanner::record_recent_linlang_write(dest, bytes);
    let link_result = tokio::fs::hard_link(&temp_path, dest).await;
    let _ = tokio::fs::remove_file(&temp_path).await;

    match link_result {
        Ok(()) => {
            record_artwork_self_write(dest, bytes).await;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            fallback_create_new_artwork(dest, bytes).await
        }
        Err(error) => {
            emby_scanner::remove_recent_linlang_write(dest);
            Err(error)
        }
    }
}

async fn write_artwork_copy(dest: &Path, bytes: &[u8], overwrite: bool) {
    if overwrite {
        if let Err(error) = emby_scanner::atomic_write_bytes(dest, bytes, "artwork").await {
            warn!(
                dest = %dest.display(),
                %error,
                "Cannot overwrite local artwork copy alongside media file"
            );
        }
        return;
    }
    if let Err(error) = write_artwork_copy_no_clobber(dest, bytes).await {
        warn!(
            dest = %dest.display(),
            %error,
            "Cannot save local artwork copy alongside media file"
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_library_tmdb_collection(
    pool: &PgPool,
    library_id: i64,
    tmdb_collection_id: &str,
    fallback_name: Option<&str>,
    min_collection_items: usize,
    cache_dir: &Path,
    language: &str,
    image_language: &str,
    proxy_url: Option<&str>,
    shared_tmdb: Option<&crate::tmdb::TmdbProvider>,
) -> anyhow::Result<()> {
    let movie_ids = emby_db::repo::collections::list_library_movie_version_ids_by_tmdb_collection(
        pool,
        library_id,
        tmdb_collection_id,
    )
    .await?;
    let existing =
        emby_db::repo::collections::find_by_tmdb_collection_id(pool, tmdb_collection_id).await?;
    if existing.is_none() && movie_ids.len() < min_collection_items.max(1) {
        return Ok(());
    }

    let collection_name = fallback_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("合集");
    let (collection_id, created) = emby_db::repo::collections::upsert_tmdb_collection(
        pool,
        tmdb_collection_id,
        collection_name,
        None,
        &movie_ids,
    )
    .await?;

    if existing.as_ref().is_some_and(|row| row.is_locked) {
        return Ok(());
    }

    let existing_overview_missing = existing
        .as_ref()
        .and_then(|row| row.overview.as_deref())
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_image_tags =
        emby_db::repo::images::list_owner_image_tags(pool, "Collection", &[collection_id]).await?;
    let has_primary_image = existing_image_tags
        .iter()
        .any(|(_, image_type, _)| image_type.eq_ignore_ascii_case("Primary"));
    let has_backdrop_image = existing_image_tags
        .iter()
        .any(|(_, image_type, _)| image_type.eq_ignore_ascii_case("Backdrop"));

    if !created && !existing_overview_missing && has_primary_image {
        return Ok(());
    }

    let owned_tmdb;
    let tmdb = if let Some(provider) = shared_tmdb {
        provider
    } else {
        let Some(provider) = collection_provider(pool, collection_id, proxy_url, language).await
        else {
            return Ok(());
        };
        owned_tmdb = provider;
        &owned_tmdb
    };
    if (created || existing_overview_missing)
        && let Err(error) =
            refresh_collection_metadata(pool, collection_id, tmdb, tmdb_collection_id, language)
                .await
    {
        warn!(%collection_id, tmdb_collection_id, %error, "Failed to refresh automatic TMDB collection metadata");
    }
    let missing_images = [
        ("Primary", has_primary_image),
        ("Backdrop", has_backdrop_image),
    ]
    .into_iter()
    .filter_map(|(kind, present)| (!present).then_some(kind))
    .collect::<Vec<_>>();
    if !missing_images.is_empty()
        && let Err(error) = refresh_collection_images(
            pool,
            collection_id,
            tmdb,
            tmdb_collection_id,
            &missing_images,
            cache_dir,
            image_language,
            proxy_url,
        )
        .await
    {
        warn!(%collection_id, tmdb_collection_id, %error, "Failed to refresh TMDB collection images");
    }
    info!(
        collection_id = %collection_id,
        tmdb_collection_id,
        created,
        members = movie_ids.len(),
        "Synced automatic TMDB movie collection"
    );
    Ok(())
}

async fn collection_provider(
    pool: &PgPool,
    collection_id: i64,
    proxy_url: Option<&str>,
    language: &str,
) -> Option<crate::tmdb::TmdbProvider> {
    // Best-effort collection metadata + artwork enrichment when TMDB API key is configured
    // (DB runtime settings with environment fallback, matching AppConfig::from_env).
    let settings = match emby_db::repo::settings::get_all(pool).await {
        Ok(settings) => settings,
        Err(error) => {
            warn!(collection_id = %collection_id, %error, "Failed to read settings for TMDB collection enrichment");
            HashMap::new()
        }
    };
    let tmdb_key = settings
        .get("tmdb_api_key")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("TMDB_API_KEY")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })?;
    Some(crate::tmdb::TmdbProvider::with_proxy(tmdb_key, 2, proxy_url).with_language(language))
}

async fn refresh_collection_metadata(
    pool: &PgPool,
    collection_id: i64,
    tmdb: &crate::tmdb::TmdbProvider,
    external_id: &str,
    language: &str,
) -> anyhow::Result<()> {
    let meta = tmdb
        .get_collection_metadata(external_id, Some(language))
        .await?;
    let name = meta.title.as_deref().filter(|v| !v.trim().is_empty());
    let overview = meta.overview.as_deref().filter(|v| !v.trim().is_empty());
    let provider_ids = serde_json::json!({ "Tmdb": external_id });
    emby_db::repo::collections::update_manual_metadata(
        pool,
        collection_id,
        name,
        overview,
        overview.is_some(),
        Some(&provider_ids),
        None,
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn refresh_collection_images(
    pool: &PgPool,
    collection_id: i64,
    tmdb: &crate::tmdb::TmdbProvider,
    external_id: &str,
    missing: &[&str],
    cache_dir: &Path,
    language: &str,
    proxy_url: Option<&str>,
) -> anyhow::Result<()> {
    let images = tmdb.get_collection_images(external_id).await?;
    let client = build_http_client(proxy_url)?;
    for &image_type in missing {
        let Some(remote) = best_remote_image(&images, image_type, language, 0) else {
            continue;
        };
        let stored = match download_image(&client, &remote.url, cache_dir).await {
            Ok(stored) => stored,
            Err(error) => {
                warn!(%collection_id, image_type, %error, "Failed to download TMDB collection image");
                continue;
            }
        };
        if let Err(error) = upsert_owned_image(
            pool,
            "Collection",
            collection_id,
            image_type,
            0,
            &stored.path,
            &stored.tag,
            stored.width.or(remote.width),
            stored.height.or(remote.height),
        )
        .await
        {
            warn!(%collection_id, image_type, %error, "Failed to store TMDB collection image");
        }
    }
    Ok(())
}

async fn hierarchy_provider_key(
    pool: &PgPool,
    item_id: i64,
    media_type: MediaType,
    provider_key: &str,
) -> anyhow::Result<Option<String>> {
    if !matches!(media_type, MediaType::Season | MediaType::Episode) {
        return Ok(None);
    }
    let hierarchy = sqlx::query_as::<_, (serde_json::Value, Option<i32>, Option<i32>)>(
        r#"SELECT series_entity.provider_ids,
                  item_entity.parent_index_number,
                  item_entity.index_number
           FROM media_versions item_version
           JOIN media_entities item_entity ON item_entity.id = item_version.entity_id
           JOIN media_versions series_version ON series_version.id = item_entity.series_id
           JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
           WHERE item_version.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    let Some((provider_ids, parent_index, index)) = hierarchy else {
        return Ok(None);
    };
    let ids = provider_ids_json_to_map(&provider_ids);
    let Some(series_id) = ids.get(provider_key) else {
        return Ok(None);
    };
    Ok(match media_type {
        MediaType::Season => index.map(|season| format!("{series_id}:{season}")),
        MediaType::Episode => parent_index
            .zip(index)
            .map(|(season, episode)| format!("{series_id}:{season}:{episode}")),
        _ => None,
    })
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

type EntitySearchKeyRow = (
    i64,
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
);

async fn propagate_extra_name_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    locked_ids: &[i64],
    extra_key: &str,
    new_name: &str,
) -> sqlx::Result<()> {
    if locked_ids.is_empty() {
        return Ok(());
    }
    let updated_rows: Vec<EntitySearchKeyRow> = sqlx::query_as(
        r#"UPDATE media_entities
               SET extra_data = jsonb_set(
                       CASE
                           WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                           THEN COALESCE(extra_data, '{}'::jsonb)
                           ELSE '{}'::jsonb
                       END,
                       ARRAY[$2::text],
                       to_jsonb($3::text),
                       true
                   ),
                   date_modified = NOW()
               WHERE id = ANY($1)
                 AND (
                       (CASE
                            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                            THEN COALESCE(extra_data, '{}'::jsonb)
                            ELSE '{}'::jsonb
                        END) ->> $2
                   ) IS DISTINCT FROM $3
               RETURNING id, name, original_title, sort_name, extra_data"#,
    )
    .bind(locked_ids)
    .bind(extra_key)
    .bind(new_name)
    .fetch_all(&mut **tx)
    .await?;
    refresh_entity_search_keys_tx(tx, &updated_rows).await
}

async fn propagate_series_name(
    pool: &PgPool,
    series_id: i64,
    series_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2c: lock target entities in ascending ID order before updating so
    // name propagation never deadlocks against concurrent playstate/metadata writes.
    let locked_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_entities WHERE series_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(series_id)
    .fetch_all(&mut *tx)
    .await?;
    propagate_extra_name_in_tx(&mut tx, &locked_ids, "SeriesName", series_name).await?;
    tx.commit().await?;
    Ok(())
}

async fn refresh_entity_search_keys_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rows: &[EntitySearchKeyRow],
) -> sqlx::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut search_texts = Vec::with_capacity(rows.len());
    let mut sort_names = Vec::with_capacity(rows.len());
    for (id, name, original_title, sort_name, extra_data) in rows {
        let (search_text, pinyin_sort_name) =
            emby_db::repo::search_index::entity_search_and_sort_keys(
                name,
                original_title.as_deref(),
                sort_name.as_deref(),
                extra_data,
            );
        ids.push(*id);
        search_texts.push(search_text);
        sort_names.push(pinyin_sort_name);
    }
    sqlx::query(
        r#"UPDATE media_entities AS target
           SET search_text = updates.search_text,
               pinyin_sort_name = updates.pinyin_sort_name
           FROM UNNEST($1::bigint[], $2::text[], $3::text[])
                AS updates(id, search_text, pinyin_sort_name)
           WHERE target.id = updates.id
             AND (
                 target.search_text IS DISTINCT FROM updates.search_text
                 OR target.pinyin_sort_name IS DISTINCT FROM updates.pinyin_sort_name
             )"#,
    )
    .bind(&ids)
    .bind(&search_texts)
    .bind(&sort_names)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn propagate_season_name(
    pool: &PgPool,
    season_id: i64,
    season_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2a -> Tier 2c: lock season version first, then all affected entities
    // in ascending ID order before updating.
    let season_entity_id: Option<i64> =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1 FOR SHARE")
            .bind(season_id)
            .fetch_optional(&mut *tx)
            .await?;
    let locked_ids: Vec<i64> = sqlx::query_scalar(
        r#"SELECT id
             FROM media_entities
            WHERE ($1::bigint IS NOT NULL AND id = $1)
               OR season_id = $2
            ORDER BY id
            FOR UPDATE"#,
    )
    .bind(season_entity_id)
    .bind(season_id)
    .fetch_all(&mut *tx)
    .await?;
    propagate_extra_name_in_tx(&mut tx, &locked_ids, "SeasonName", season_name).await?;
    tx.commit().await?;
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
        local_image_type, metadata_result_priority, order_sources, person_id,
    };
    use crate::provider::{
        MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery, MetadataSearchResult,
        PersonInfo, RemoteImageResult,
    };

    struct TestProvider(&'static str);

    #[derive(Default)]
    struct SearchFixture(std::sync::Mutex<Vec<(String, Option<i32>)>>);

    #[async_trait]
    impl MetadataProvider for SearchFixture {
        fn name(&self) -> &str {
            "test"
        }
        fn priority(&self) -> u32 {
            1
        }
        fn supports(&self, _: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            query: &MetadataSearchQuery,
        ) -> AppResult<Vec<MetadataSearchResult>> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((query.name.clone(), query.year));
            let hit = |name: &str, id: &str, year| MetadataSearchResult {
                name: name.into(),
                year: Some(year),
                external_id: id.into(),
                provider_name: self.name().into(),
                provider_ids: HashMap::new(),
                original_name: None,
                alternate_names: Vec::new(),
                premiere_date: None,
                overview: None,
                image_url: None,
            };
            let mut results = vec![hit("Unrelated", "1", 2020)];
            if query.name == "Dune" && query.year.is_none() {
                results.push(hit("Dune", "2", 1984));
                results.push(hit("Dune", "3", 2021));
            }
            Ok(results)
        }

        async fn get_metadata(
            &self,
            _: &str,
            _: MediaType,
            _: Option<&str>,
        ) -> AppResult<MetadataResult> {
            Ok(MetadataResult::default())
        }

        async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn bilingual_search_retries_without_filter_but_retains_year_evidence() -> AppResult<()> {
        let provider = SearchFixture::default();
        let query = MetadataSearchQuery {
            name: "沙丘 Dune".into(),
            year: Some(2020),
            ..Default::default()
        };
        let hit = super::search_candidates(&provider, query).await?;
        assert_eq!(hit.map(|h| h.external_id).as_deref(), Some("3"));
        let calls = provider.0.into_inner().unwrap_or_else(|e| e.into_inner());
        let expected = [Some(2020), None]
            .into_iter()
            .flat_map(|year| ["沙丘 Dune", "沙丘", "Dune"].map(|title| (title.to_owned(), year)))
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_hits_never_produce_a_lookup() -> AppResult<()> {
        let provider = SearchFixture::default();
        let query = MetadataSearchQuery {
            name: "Missing".into(),
            year: Some(2020),
            ..Default::default()
        };
        assert!(super::search_candidates(&provider, query).await?.is_none());
        Ok(())
    }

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
    fn cleans_yearless_releases_without_removing_title_numbers() {
        for tag in [
            "4K", "2160p", "1080p", "720p", "WEB-DL", "WebRip", "Bluray", "BDRip", "REMUX", "x265",
            "x264", "HEVC", "AVC", "H265", "H264", "10bit", "HDR", "HDR10", "DV", "DoVi", "atmos",
            "truehd", "DTS", "AAC", "FLAC", "中字", "国语", "双语", "繁中", "简中", "CD1", "Disc2",
            "Part3",
        ] {
            for raw in [format!("Some.{tag}.Movie"), format!("Some.Movie.{tag}")] {
                assert_eq!(
                    clean_title_and_year(&raw),
                    ("Some Movie".into(), None),
                    "{raw}"
                );
            }
        }
        for (raw, expected) in [
            ("Dune.2160p.WEB-DL.HDR10.10bit.HEVC-GROUP", "Dune"),
            ("Movie.1080p-GROUP", "Movie"),
            ("Movie.WEB-DL-GROUP", "Movie"),
            ("X-MEN", "X-MEN"),
            ("THE A-TEAM", "THE A-TEAM"),
            ("G-FORCE", "G-FORCE"),
            ("Movie [1080p]", "Movie"),
            ("[4K] Movie (双语)", "Movie"),
            ("Some.Movie [双语] [1080P] x265-Team", "Some Movie"),
            ("2001 A Space Odyssey", "2001 A Space Odyssey"),
            ("0.5的男人.1080p.国语", "0.5的男人"),
            ("99.9", "99.9"),
            ("Blade Runner 2049", "Blade Runner 2049"),
            ("Show.1x02.Title", "Show"),
        ] {
            assert_eq!(clean_title_and_year(raw), (expected.into(), None), "{raw}");
        }
    }

    #[test]
    fn classifies_named_and_numbered_local_sidecar_images() {
        let media = Path::new("/media/Movie.mkv");
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-poster.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie.fanart-2.png")
            ),
            Some("Backdrop")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, Some(media), Path::new("/media/logo.png")),
            Some("Logo")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-trailer.jpg")
            ),
            None
        );
        assert_eq!(
            local_image_type(
                MediaType::Episode,
                Some(Path::new("/tv/Show/Season 01/Show S01E01.mkv")),
                Path::new("/tv/Show/Season 01/Show S01E01-thumb.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Movie,
                Some(media),
                Path::new("/media/Movie-thumb.jpg")
            ),
            Some("Thumb")
        );
        assert_eq!(
            local_image_type(MediaType::Series, None, Path::new("/tv/Show/show.jpg")),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(
                MediaType::Season,
                None,
                Path::new("/tv/Show/season01-poster.jpg")
            ),
            Some("Primary")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, None, Path::new("/media/discart.png")),
            Some("Disc")
        );
        assert_eq!(
            local_image_type(MediaType::Movie, None, Path::new("/media/extrafanart.jpg")),
            Some("Backdrop")
        );
    }

    #[test]
    fn remote_image_fetch_stops_only_after_every_supported_type_is_filled() {
        let defaults = ScrapeOptions::default();
        let tags = HashMap::from([
            ("Primary".into(), "primary".into()),
            ("Logo".into(), "logo".into()),
            ("Thumb".into(), "thumb".into()),
            ("Banner".into(), "banner".into()),
        ]);
        assert!(!image_requirements_satisfied(&tags, &[], &defaults));
        assert!(image_requirements_satisfied(
            &tags,
            &["backdrop".into()],
            &defaults
        ));

        let multi_backdrop = ScrapeOptions {
            image_options: vec![
                super::ImageOptionConfig {
                    image_type: "Primary".into(),
                    limit: 1,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Backdrop".into(),
                    limit: 2,
                    min_width: 1280,
                },
                super::ImageOptionConfig {
                    image_type: "Logo".into(),
                    limit: 0,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Thumb".into(),
                    limit: 0,
                    min_width: 0,
                },
                super::ImageOptionConfig {
                    image_type: "Banner".into(),
                    limit: 0,
                    min_width: 0,
                },
            ],
            ..Default::default()
        };
        let only_primary = HashMap::from([("Primary".into(), "p".into())]);
        assert!(!image_requirements_satisfied(
            &only_primary,
            &["b1".into()],
            &multi_backdrop
        ));
        assert!(image_requirements_satisfied(
            &only_primary,
            &["b1".into(), "b2".into()],
            &multi_backdrop
        ));

        // Partial Emby-style override (only Backdrop configured) keeps default Primary limit = 1.
        let partial_override = ScrapeOptions {
            image_options: vec![super::ImageOptionConfig {
                image_type: "Backdrop".into(),
                limit: 3,
                min_width: 1280,
            }],
            ..Default::default()
        };
        assert_eq!(partial_override.image_limit("Primary"), 1);
        assert_eq!(partial_override.image_limit("Backdrop"), 3);
        assert_eq!(partial_override.image_limit("Disc"), 0);
    }

    #[test]
    fn staged_image_prefers_measured_dimensions_and_falls_back_per_axis() {
        let remote = RemoteImageResult {
            url: "https://example.test/poster.jpg".into(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: Some(1000),
            height: Some(1500),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: None,
            vote_count: None,
        };
        let mut stored = super::StoredImageBlob {
            path: "poster.jpg".into(),
            tag: "poster".into(),
            width: Some(600),
            height: Some(900),
            size: 128,
            format: "jpg".into(),
            already_existed: false,
        };
        let staged = super::stage_image("Primary", 0, &stored, Some(&remote));
        assert_eq!((staged.width, staged.height), (Some(600), Some(900)));

        stored.height = None;
        let staged = super::stage_image("Primary", 0, &stored, Some(&remote));
        assert_eq!((staged.width, staged.height), (Some(600), Some(1500)));
    }

    #[test]
    fn textless_backdrops_localized_posters_and_established_ratings_rank_first() {
        let sample = |language: Option<&str>, rating, votes| RemoteImageResult {
            url: String::new(),
            thumbnail_url: None,
            image_type: "Primary".into(),
            width: Some(1920),
            height: None,
            language: language.map(str::to_owned),
            provider_name: "test".into(),
            rating: Some(rating),
            vote_count: Some(votes),
        };
        let textless = sample(None, 1.0, 1);
        let local = sample(Some("zh-CN"), 9.0, 100);
        let base = sample(Some("zh"), 9.5, 100);
        let english = sample(Some("en"), 9.8, 100);
        let score =
            |image: &RemoteImageResult, kind: &str| super::remote_image_score(image, kind, "zh-CN");
        assert!(score(&textless, "Backdrop") > score(&local, "Backdrop"));
        for kind in ["Primary", "Logo", "Banner"] {
            assert!(score(&local, kind) > score(&base, kind));
            assert!(score(&base, kind) > score(&textless, kind));
        }
        assert!(score(&local, "Backdrop") > score(&base, "Backdrop"));
        assert!(score(&base, "Backdrop") > score(&english, "Backdrop"));
        let popular = sample(None, 8.5, 200);
        let rare = sample(None, 10.0, 1);
        assert!(score(&popular, "Primary") > score(&rare, "Primary"));
    }

    #[test]
    fn image_ranking_respects_min_width_and_textless_preference() {
        let small = RemoteImageResult {
            url: "https://example.test/small.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(640),
            height: Some(360),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: Some(9.0),
            vote_count: Some(10),
        };
        let hd_zh = RemoteImageResult {
            url: "https://example.test/zh.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(1920),
            height: Some(1080),
            language: Some("zh".into()),
            provider_name: "TheMovieDb".into(),
            rating: Some(6.0),
            vote_count: Some(5),
        };
        let hd_textless = RemoteImageResult {
            url: "https://example.test/none.jpg".into(),
            thumbnail_url: None,
            image_type: "Backdrop".into(),
            width: Some(1920),
            height: Some(1080),
            language: None,
            provider_name: "TheMovieDb".into(),
            rating: Some(7.0),
            vote_count: Some(8),
        };

        let images = [small, hd_zh, hd_textless];
        let ranked_zh = super::ranked_remote_images(&images, "Backdrop", "zh-CN", 1280);
        assert_eq!(ranked_zh.len(), 2);
        assert_eq!(ranked_zh[0].url, "https://example.test/none.jpg");
        assert_eq!(ranked_zh[1].url, "https://example.test/zh.jpg");

        let ranked_none = super::ranked_remote_images(&images, "Backdrop", "none", 1280);
        assert_eq!(ranked_none.len(), 2);
        assert_eq!(ranked_none[0].url, "https://example.test/none.jpg");
    }

    #[test]
    fn local_artwork_destination_handles_movie_series_season_and_episode() {
        use std::path::PathBuf;
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix (1999)/Matrix.mkv"),
                "Movie",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/movies/Matrix (1999)/poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix.mkv"),
                "Movie",
                "Primary",
                0,
                "jpg",
                false,
                true
            ),
            Some(PathBuf::from("/media/movies/Matrix-poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix (1999)/Matrix.mkv"),
                "Movie",
                "Backdrop",
                1,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/movies/Matrix (1999)/fanart1.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/movies/Matrix.mkv"),
                "Movie",
                "Backdrop",
                0,
                "jpg",
                false,
                true
            ),
            Some(PathBuf::from("/media/movies/Matrix-fanart.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad"),
                "Series",
                "Logo",
                0,
                "png",
                false,
                false
            ),
            Some(PathBuf::from("/media/tv/Breaking Bad/clearlogo.png"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1"),
                "Season",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from("/media/tv/Breaking Bad/Season 1/poster.jpg"))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1/S01E01.mkv"),
                "Episode",
                "Primary",
                0,
                "jpg",
                false,
                false
            ),
            Some(PathBuf::from(
                "/media/tv/Breaking Bad/Season 1/S01E01-thumb.jpg"
            ))
        );
        assert_eq!(
            super::local_artwork_destination(
                Path::new("/media/tv/Breaking Bad/Season 1/S01E01.mkv"),
                "Episode",
                "Backdrop",
                0,
                "jpg",
                false,
                false
            ),
            None
        );
    }

    #[test]
    fn credits_preserve_group_order_roles_and_actor_only_sort_order() {
        let person = PersonInfo {
            name: "Alex".into(),
            role: Some("Story".into()),
            order: Some(2),
            provider_ids: HashMap::from([("Tmdb".into(), "7".into())]),
            ..Default::default()
        };
        let credits = super::people_json(&MetadataResult {
            actors: vec![person.clone()],
            directors: vec![person.clone()],
            writers: vec![person],
            ..Default::default()
        });
        assert_eq!(credits[0]["Type"], "Actor");
        assert_eq!(credits[0]["Id"], "tmdb-person-7");
        assert_eq!(credits[0]["Role"], "Story");
        assert_eq!(credits[0]["SortOrder"], 2);
        assert_eq!(credits[1]["Type"], "Director");
        assert_eq!(credits[1]["Role"], "Director");
        assert!(credits[1].get("SortOrder").is_none());
        assert_eq!(credits[2]["Type"], "Writer");
        assert_eq!(credits[2]["Role"], "Story");
        assert!(credits[2].get("SortOrder").is_none());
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
    fn background_misses_only_dispatch_for_explicit_replacement() {
        assert!(super::dispatch_on_miss("Primary", false));
        assert!(super::dispatch_on_miss("Primary", true));
        assert!(!super::dispatch_on_miss("Backdrop", false));
        assert!(super::dispatch_on_miss("Backdrop", true));
        assert!(!super::dispatch_on_miss("Thumb", true));
    }

    #[test]
    fn posterizarr_is_explicit_and_preserves_order() {
        let stub = TestProvider("Stub");
        let providers = ["TheMovieDb", "Posterizarr", "FanArt"].map(|name| ScrapeSource {
            name,
            priority: 1,
            provider: &stub,
        });
        for order in [
            vec!["Posterizarr", "FanArt", "TheMovieDb"],
            vec!["FanArt", "Posterizarr"],
            vec!["Posterizarr"],
        ] {
            let lib =
                serde_json::json!({"TypeOptions": [{"Type": "Movie", "ImageFetchers": order}]});
            let opts = ScrapeOptions::from_library_options(&lib, "Movie");
            let names = super::ordered_images(&providers, &opts)
                .iter()
                .map(|s| s.name)
                .collect::<Vec<_>>();
            assert_eq!(names, order);
            let other = ScrapeOptions::from_library_options(&lib, "Episode");
            assert!(!other.image_fetcher_order.iter().any(|s| s == "Posterizarr"));
        }
        let defaults = super::ordered_images(&providers, &ScrapeOptions::default());
        assert_eq!(defaults.len(), 2);
        assert!(defaults.iter().all(|s| s.name != "Posterizarr"));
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

    #[test]
    fn bangumi_is_excluded_when_unconfigured_and_respects_explicit_order() {
        let stub = TestProvider("Stub");
        let providers = [
            ScrapeSource {
                name: "TheMovieDb",
                priority: 1,
                provider: &stub,
            },
            ScrapeSource {
                name: "TheTvDb",
                priority: 2,
                provider: &stub,
            },
            ScrapeSource {
                name: "FanArt",
                priority: 3,
                provider: &stub,
            },
            ScrapeSource {
                name: "Bangumi",
                priority: 4,
                provider: &stub,
            },
        ];

        // Unconfigured library must exclude Bangumi from both metadata and image sources
        let defaults = ScrapeOptions::default();
        let default_meta: Vec<_> = super::ordered_metadata_sources(&providers, &defaults, false)
            .iter()
            .map(|s| s.name)
            .collect();
        let default_img: Vec<_> = super::ordered_images(&providers, &defaults)
            .iter()
            .map(|s| s.name)
            .collect();
        assert!(!default_meta.contains(&"Bangumi"));
        assert!(!default_img.contains(&"Bangumi"));

        // Explicitly configured ["Bangumi", "TheMovieDb"] places Bangumi first
        let lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Series",
                "MetadataFetchers": ["Bangumi", "TheMovieDb"],
                "MetadataFetcherOrder": ["Bangumi", "TheMovieDb"],
                "ImageFetchers": ["bgm", "TheMovieDb"]
            }]
        });
        let opts = ScrapeOptions::from_library_options(&lib, "Series");
        let meta_names: Vec<_> = super::ordered_metadata_sources(&providers, &opts, false)
            .iter()
            .map(|s| s.name)
            .collect();
        let img_names: Vec<_> = super::ordered_images(&providers, &opts)
            .iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(meta_names, vec!["Bangumi", "TheMovieDb"]);
        assert_eq!(img_names, vec!["Bangumi", "TheMovieDb"]);
    }

    #[test]
    fn provider_bundle_effective_sources_respect_bangumi_opt_in() {
        let bangumi_only = super::ProviderBundle {
            bangumi: Some(std::sync::Arc::new(crate::bangumi::BangumiProvider::new(
                None, 2,
            ))),
            ..Default::default()
        };

        // Raw scrape_sources() includes Bangumi, but unconfigured libraries must remain inactive.
        assert!(!bangumi_only.scrape_sources().is_empty());
        assert!(!bangumi_only.has_effective_sources_for_options(&ScrapeOptions::default()));
        assert!(!bangumi_only.has_effective_sources_for_library(&serde_json::json!({}), "movies"));
        assert!(!bangumi_only.has_effective_sources_for_library(&serde_json::json!({}), "tvshows"));

        // Configured non-Bangumi libraries (e.g. default TMDB-only without an API key) remain inactive.
        let tmdb_only_lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Movie",
                "MetadataFetchers": ["TheMovieDb"],
                "ImageFetchers": ["TheMovieDb"]
            }]
        });
        assert!(!bangumi_only.has_effective_sources_for_library(&tmdb_only_lib, "movies"));
        assert!(!bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&tmdb_only_lib, "Movie")
        ));

        // Enabling Bangumi in MetadataFetchers activates matching options and TV library.
        let bangumi_meta_lib = serde_json::json!({
            "TypeOptions": [
                {
                    "Type": "Series",
                    "MetadataFetchers": [],
                    "ImageFetchers": []
                },
                {
                    "Type": "Episode",
                    "MetadataFetchers": ["Bangumi"],
                    "ImageFetchers": []
                }
            ]
        });
        assert!(!bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_meta_lib, "Series")
        ));
        assert!(bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_meta_lib, "Episode")
        ));
        assert!(bangumi_only.has_effective_sources_for_library(&bangumi_meta_lib, "tvshows"));

        // Enabling Bangumi in ImageFetchers alone also activates the options and movie library.
        let bangumi_image_lib = serde_json::json!({
            "TypeOptions": [{
                "Type": "Movie",
                "MetadataFetchers": [],
                "ImageFetchers": ["Bangumi"]
            }]
        });
        assert!(bangumi_only.has_effective_sources_for_options(
            &ScrapeOptions::from_library_options(&bangumi_image_lib, "Movie")
        ));
        assert!(bangumi_only.has_effective_sources_for_library(&bangumi_image_lib, "movies"));
    }

    #[test]
    fn bangumi_external_urls_and_nfo_export_include_bangumi_id() {
        let series = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "400602".into())]),
            ..Default::default()
        };
        let series_urls = super::build_external_urls(&series, MediaType::Series);
        assert_eq!(
            series_urls,
            serde_json::json!([{"Name": "Bangumi", "Url": "https://bgm.tv/subject/400602"}])
        );
        let nfo = super::build_nfo_data(&series, "Series");
        assert_eq!(nfo.bangumi_id.as_deref(), Some("400602"));

        let episode = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "900203".into())]),
            ..Default::default()
        };
        let ep_urls = super::build_external_urls(&episode, MediaType::Episode);
        assert_eq!(
            ep_urls,
            serde_json::json!([{"Name": "Bangumi", "Url": "https://bgm.tv/ep/900203"}])
        );
    }
}

/// 计算图片文件的 tag
const MAX_LOCAL_IMAGE_HASH_BYTES: u64 = 32 * 1024 * 1024;

async fn compute_tag(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    if let Ok(mut file) = tokio::fs::File::open(path).await
        && let Ok(meta) = file.metadata().await
        && meta.is_file()
        && meta.len() > 0
        && meta.len() <= MAX_LOCAL_IMAGE_HASH_BYTES
    {
        let mut hasher = Sha256::new();
        let mut buf = vec![0_u8; 16 * 1024];
        let mut read_ok = true;
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        if read_ok {
            let digest = hasher.finalize();
            return hex::encode(&digest[..8]);
        }
    }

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

fn stage_image(
    image_type: &str,
    image_index: i32,
    stored: &StoredImageBlob,
    remote: Option<&RemoteImageResult>,
) -> StagedImage {
    let width = stored
        .width
        .or_else(|| remote.and_then(|image| image.width));
    let height = stored
        .height
        .or_else(|| remote.and_then(|image| image.height));
    StagedImage {
        image_type: image_type.to_owned(),
        image_index,
        path: stored.path.to_string_lossy().into_owned(),
        tag: stored.tag.clone(),
        width: width.and_then(|w| i32::try_from(w).ok()),
        height: height.and_then(|h| i32::try_from(h).ok()),
        format: stored.format.clone(),
        size: Some(stored.size),
    }
}

#[allow(clippy::too_many_arguments)]
async fn upsert_owned_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
    image_type: &str,
    image_index: i32,
    path: &Path,
    tag: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> emby_core::error::AppResult<()> {
    upsert_owned_image_at_index(
        pool,
        owner_type,
        owner_id,
        image_type,
        (image_type != "Backdrop").then_some(image_index),
        path,
        tag,
        width,
        height,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upsert_owned_image_at_index(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
    image_type: &str,
    image_index: Option<i32>,
    path: &Path,
    tag: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> emby_core::error::AppResult<()> {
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

    emby_db::repo::images::upsert_owner_image(
        pool,
        owner_type,
        owner_id,
        image_type,
        image_index,
        &path_str,
        tag,
        width.and_then(|value| i32::try_from(value).ok()),
        height.and_then(|value| i32::try_from(value).ok()),
        size,
        &ext,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod decoupling_unit_tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    fn sample_row(item_type: &str) -> MediaItemRow {
        MediaItemRow {
            id: 100,
            entity_id: 200,
            presentation_id: 300,
            guid: None,
            etag: None,
            name: "Inception".into(),
            original_title: None,
            sort_name: None,
            r#type: item_type.into(),
            parent_id: None,
            series_id: None,
            season_id: None,
            index_number: None,
            parent_index_number: None,
            production_year: Some(2010),
            community_rating: Some(8.8),
            official_rating: None,
            date_created: Utc::now(),
            date_modified: None,
            premiere_date: None,
            end_date: None,
            run_time_ticks: None,
            is_folder: false,
            path: Some("/movies/Inception.mkv".into()),
            library_id: 10,
            overview: Some("A thief who steals corporate secrets.".into()),
            tagline: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            average_frame_rate: None,
            container: None,
            size: None,
            media_source_run_time_ticks: None,
            media_sources: json!([]),
            media_streams: json!([]),
            provider_ids: json!({ "Tmdb": "27205", "Imdb": "tt1375666" }),
            image_tags: json!({ "Primary": "abc123" }),
            backdrop_image_tags: json!([]),
            people: json!([]),
            genres: json!(["Sci-Fi"]),
            studios: json!([]),
            tags: json!([]),
            chapters: json!([]),
            external_urls: json!([{"Name": "TheMovieDb", "Url": "https://www.themoviedb.org/movie/27205"}]),
            remote_trailers: json!([]),
            locked_fields: json!([]),
            extra_data: json!({}),
            is_locked: false,
            tmdb_collection_id: None,
            tmdb_collection_name: None,
            strm_target: None,
            intro_start_ticks: None,
            intro_end_ticks: None,
            credits_start_ticks: None,
        }
    }

    #[test]
    fn nfo_locks_prevent_remote_backfill_and_merge_with_existing_locks() -> AppResult<()> {
        let local = nfo_to_metadata_result(emby_scanner::nfo::parse_str(
            "<movie><title>Local</title><lockedfields>Overview|Tags</lockedfields></movie>",
        )?);
        let remote = MetadataResult {
            overview: Some("Remote".into()),
            tagline: Some("Allowed".into()),
            tags: vec!["Remote".into()],
            ..Default::default()
        };
        let combined = merge(&[(0, local.clone()), (1, remote.clone())]);
        assert!(combined.overview.is_none());
        assert!(combined.tags.is_empty());
        assert_eq!(combined.tagline.as_deref(), Some("Allowed"));
        assert_eq!(
            merged_lock_fields(&["Name".into(), "overview".into()], &combined.locked_fields),
            Some(json!(["Name", "overview", "Tags"]))
        );
        let locked = MetadataResult {
            lock_data: true,
            ..local
        };
        let result = merge(&[(0, locked), (1, remote)]);
        assert!(result.lock_data);
        assert!(result.tagline.is_none());
        assert_eq!(result.title.as_deref(), Some("Local"));
        Ok(())
    }

    #[test]
    fn nfo_person_and_collection_survive_scrape_and_export() -> AppResult<()> {
        let nfo = emby_scanner::nfo::parse_str(
            r#"<movie>
            <country>Japan</country><set><name>Collection</name><tmdbid>55</tmdbid></set>
            <actor><name>Local</name><imdbid>nm123</imdbid><role>Host</role></actor>
        </movie>"#,
        )?;
        let tmdb = MetadataResult {
            actors: vec![PersonInfo {
                name: "Local".into(),
                image_url: Some("profile.jpg".into()),
                provider_ids: HashMap::from([("Tmdb".into(), "42".into())]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let merged = merge(&[(0, nfo_to_metadata_result(nfo)), (1, tmdb)]);
        assert_eq!(merged.collection_id.as_deref(), Some("55"));
        assert_eq!(merged.collection_name.as_deref(), Some("Collection"));
        assert_eq!(merged.production_locations, ["Japan"]);
        assert_eq!(merged.actors.len(), 1);
        assert_eq!(person_id(&merged.actors[0]), "tmdb-person-42");
        assert_eq!(merged.actors[0].image_url.as_deref(), Some("profile.jpg"));
        let data = build_nfo_data(&merged, "Movie");
        let xml = emby_scanner::nfo_writer::patch_nfo_xml(&data, None);
        let parsed = emby_scanner::nfo::parse_str(&xml)?;
        assert_eq!(parsed.actors[0].provider_ids["Imdb"], "nm123");
        assert_eq!(parsed.actors[0].provider_ids["Tmdb"], "42");
        assert_eq!(parsed.actors[0].thumb.as_deref(), Some("profile.jpg"));
        assert_eq!(parsed.collection_tmdb_id.as_deref(), Some("55"));
        Ok(())
    }

    #[tokio::test]
    async fn failed_nfo_reads_block_writes_and_absent_files_allow_them() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("linlang-nfo-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let options = ScrapeOptions {
            read_local_metadata: true,
            save_local_metadata: true,
            ..Default::default()
        };
        for (kind, media, sidecar) in [
            ("Series", dir.clone(), "tvshow.nfo"),
            ("Movie", dir.join("Film.mkv"), "Film.nfo"),
            ("Episode", dir.join("S01E01.mkv"), "S01E01.nfo"),
        ] {
            let path = dir.join(sidecar);
            let absent = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            let remote = MetadataResult {
                title: Some("Remote".into()),
                ..Default::default()
            };
            save_local_nfo(absent.write_path.as_deref(), &remote, kind).await;
            assert_eq!(parse_file(&path).await?.title.as_deref(), Some("Remote"));
            let invalid = "<title>Original</broken>";
            tokio::fs::write(&path, invalid).await?;
            let failed = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            assert!(failed.metadata.is_none());
            save_local_nfo(failed.write_path.as_deref(), &remote, kind).await;
            assert_eq!(tokio::fs::read_to_string(&path).await?, invalid);

            tokio::fs::write(&path, "<movie><title>Original</title></movie>").await?;
            let loaded = LocalNfo::prepare(Some(&media), None, kind, &options).await;
            assert_eq!(loaded.write_path.as_ref(), Some(&path));
            assert_eq!(
                loaded
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.title.as_deref()),
                Some("Original")
            );
        }
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_nfo_symlink_blocks_automatic_write() -> anyhow::Result<()> {
        let media = std::env::temp_dir().join(format!("linlang-{}.mkv", Uuid::new_v4()));
        let path = media.with_extension("nfo");
        let target = media.with_extension("missing");
        tokio::fs::symlink(&target, &path).await?;
        assert!(LocalNfo::read_checked(&path).await.is_err());
        for read_local_metadata in [true, false] {
            let options = ScrapeOptions {
                read_local_metadata,
                save_local_metadata: true,
                ..Default::default()
            };
            let local = LocalNfo::prepare(Some(&media), None, "Movie", &options).await;
            assert!(local.write_path.is_none());
            save_local_nfo(
                local.write_path.as_deref(),
                &MetadataResult::default(),
                "Movie",
            )
            .await;
            assert_eq!(tokio::fs::read_link(&path).await?, target);
        }
        tokio::fs::remove_file(path).await?;
        Ok(())
    }

    #[tokio::test]
    async fn alternate_reader_cannot_bypass_failed_destination_check() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("linlang-nfo-{}", Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let media = dir.join("film.mkv");
        let alternate = dir.join("movie.nfo");
        tokio::fs::write(&alternate, "<movie><title>Local</title></movie>").await?;
        tokio::fs::write(dir.join("film.nfo"), [0xff]).await?;
        for read_local_metadata in [true, false] {
            let options = ScrapeOptions {
                read_local_metadata,
                save_local_metadata: true,
                ..Default::default()
            };
            let local = LocalNfo::prepare(Some(&media), Some(&alternate), "Movie", &options).await;
            assert_eq!(local.metadata.is_some(), read_local_metadata);
            assert!(local.write_path.is_none());
        }
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn oversized_nfo_disables_automatic_write() -> anyhow::Result<()> {
        let media = std::env::temp_dir().join(format!("linlang-{}.mkv", Uuid::new_v4()));
        let path = media.with_extension("nfo");
        let file = tokio::fs::File::create(&path).await?;
        file.set_len(8 * 1024 * 1024 + 1).await?;
        drop(file);
        let options = ScrapeOptions {
            read_local_metadata: true,
            save_local_metadata: true,
            ..Default::default()
        };
        let local = LocalNfo::prepare(Some(&media), None, "Movie", &options).await;
        tokio::fs::remove_file(path).await?;
        assert!(local.write_path.is_none());
        assert!(local.metadata.is_none());
        Ok(())
    }

    // Any unexpected SQL (early canonical attach, stale series fallback or
    // catalogue replacement) fails the test without needing a running server.
    async fn closed_pool() -> anyhow::Result<PgPool> {
        let pool = PgPool::connect_lazy("postgres://localhost:1/unused")?;
        pool.close().await;
        Ok(pool)
    }

    fn artwork_session<'a>(
        pool: &'a PgPool,
        row: &'a MediaItemRow,
        options: &'a ScrapeOptions,
        cache_dir: &'a Path,
    ) -> ScrapeSession<'a> {
        ScrapeSession {
            pool,
            row,
            item_id: row.id,
            name: &row.name,
            item_type: "Movie",
            media_type: MediaType::Movie,
            media_path: None,
            local_image_paths: &[],
            cache_dir,
            lang: "en",
            proxy_url: None,
            options,
            collection_provider: None,
            has_image_providers: true,
            tvdb_available: false,
            allow_dedup_reuse: false,
            provider_guard: None,
        }
    }

    #[tokio::test]
    async fn locked_nfo_imports_local_values_without_replacing_database_locks() -> anyhow::Result<()>
    {
        let pool = closed_pool().await?;
        let mut row = sample_row("Movie");
        row.locked_fields = json!(["Overview"]);
        let options = ScrapeOptions {
            replace_metadata: true,
            ..Default::default()
        };
        let session = artwork_session(&pool, &row, &options, Path::new("."));
        let local = nfo_to_metadata_result(emby_scanner::nfo::parse_str(
            "<movie><lockdata>true</lockdata><lockedfields>Name|Cast</lockedfields>\
             <title>Local</title><plot>Sidecar</plot><country>China</country>\
             <set><name>Films</name><tmdbid>90</tmdbid></set></movie>",
        )?);
        let update = metadata_update(&session, &row, &local, row.provider_ids.clone(), false);
        assert_eq!(update.is_locked, Some(true));
        assert_eq!(
            update.locked_fields,
            Some(json!(["Overview", "Name", "Cast"]))
        );
        assert_eq!(update.name.as_deref(), Some("Local"));
        assert!(update.overview.is_none());
        assert!(update.people.is_none());
        assert!(update.genres.is_none());
        assert_eq!(
            update.extra_data,
            Some(json!({"ProductionLocations": ["China"]}))
        );
        assert_eq!(update.tmdb_collection_id.as_deref(), Some("90"));
        assert_eq!(update.tmdb_collection_name.as_deref(), Some("Films"));
        Ok(())
    }

    #[tokio::test]
    async fn path_tag_binds_even_when_title_would_fail_scoring() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let row = sample_row("Movie");
        let options = ScrapeOptions {
            read_local_metadata: true,
            ..Default::default()
        };
        let identity = IdentityResolution::new(
            &json!({}),
            None,
            Some(Path::new("/films/Other [tmdbid=123].mkv")),
            "Movie",
            &options,
        );
        let session = artwork_session(&pool, &row, &options, Path::new("."));
        let source = ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let mut error = None;
        let result = session
            .provider_lookup(&source, &identity, "Other", None, &mut error)
            .await?;
        assert!(matches!(result, Some(ProviderLookup::ById(id)) if id == "123"));
        assert!(error.is_none());
        Ok(())
    }

    async fn serve_artwork(listener: tokio::net::TcpListener) -> anyhow::Result<Vec<String>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut seen = Vec::new();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2).write_to(&mut png, image::ImageFormat::Png)?;
        // Require all four independent types before sending any response.
        for count in [4, 1, 1] {
            let mut sockets = Vec::new();
            for _ in 0..count {
                let (socket, _) = listener.accept().await?;
                sockets.push(BufReader::new(socket));
            }
            for mut socket in sockets {
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    anyhow::ensure!(socket.read_line(&mut request).await? > 0);
                }
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                seen.push(path.to_owned());
                let (status, body): (&str, &[u8]) = match path {
                    "/missing" => ("404 Not Found", b""),
                    "/broken" => ("200 OK", b"invalid"),
                    _ => ("200 OK", png.get_ref()),
                };
                let headers = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                socket.get_mut().write_all(headers.as_bytes()).await?;
                socket.get_mut().write_all(body).await?;
            }
        }
        Ok(seen)
    }

    #[tokio::test]
    async fn downloads_four_slots_concurrently_and_falls_back_in_rank_order() -> anyhow::Result<()>
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let image = |kind: &str, path: &str| RemoteImageResult {
            url: format!("http://{address}/{path}"),
            thumbnail_url: None,
            image_type: kind.into(),
            width: None,
            height: None,
            language: None,
            provider_name: "test".into(),
            rating: None,
            vote_count: None,
        };
        let images = [
            image("Primary", "missing"),
            image("Primary", "missing"),
            image("Primary", "broken"),
            image("Primary", "ok"),
            image("Primary", "unused"),
            image("Primary", "over-limit"),
            image("Logo", "logo"),
            image("Thumb", "thumb"),
            image("Banner", "banner"),
        ];
        let mut artwork = ArtworkRefresh {
            client: reqwest::Client::builder().no_proxy().build()?,
            entity_id: 1,
            tags: HashMap::new(),
            backdrops: Vec::new(),
            downloaded: HashSet::new(),
            staged: Vec::new(),
            changed: false,
        };
        let dir = std::env::temp_dir().join(format!("art-{}", Uuid::new_v4()));
        let pool = closed_pool().await?;
        let row = sample_row("Movie");
        let options = ScrapeOptions {
            replace_images: true,
            ..Default::default()
        };
        let session = artwork_session(&pool, &row, &options, &dir);
        assert_eq!(artwork.plan(&images, "en", &options)[0].candidates.len(), 4);
        let (seen, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                serve_artwork(listener),
                artwork.fill(&session, &images, "en")
            )
        })
        .await?;
        let seen = seen?;
        assert!(seen[..4].iter().any(|path| path == "/missing"));
        assert_eq!(seen[4..], ["/broken", "/ok"]);
        let order: Vec<_> = artwork
            .staged
            .iter()
            .map(|s| s.image_type.as_str())
            .collect();
        assert_eq!(order, ["Primary", "Logo", "Thumb", "Banner"]);
        assert_eq!(artwork.staged[0].width, Some(2));
        // The server is now gone. A repeated request must reuse the 404.
        let missing = download_image(&artwork.client, &images[0].url, &dir).await;
        assert!(matches!(missing, Err(AppError::NotFound(_))));
        tokio::fs::remove_dir_all(dir).await?;
        Ok(())
    }

    struct FixtureProvider(&'static str);

    #[async_trait::async_trait]
    impl MetadataProvider for FixtureProvider {
        fn name(&self) -> &str {
            self.0
        }

        fn priority(&self) -> u32 {
            1
        }

        fn supports(&self, _: MediaType) -> bool {
            true
        }

        async fn search(
            &self,
            query: &MetadataSearchQuery,
        ) -> AppResult<Vec<crate::provider::MetadataSearchResult>> {
            assert_eq!(self.name(), "TheTvDb");
            assert_eq!(query.provider_ids["Tmdb"], "111");
            Ok(vec![crate::provider::MetadataSearchResult {
                provider_name: self.name().into(),
                external_id: "77".into(),
                name: query.name.clone(),
                original_name: None,
                alternate_names: Vec::new(),
                year: query.year,
                premiere_date: None,
                overview: None,
                image_url: None,
                provider_ids: HashMap::from([("Tvdb".into(), "77".into())]),
            }])
        }

        async fn get_metadata(
            &self,
            id: &str,
            _: MediaType,
            _: Option<&str>,
        ) -> AppResult<MetadataResult> {
            let provider_ids = match self.name() {
                "TheTvDb" => {
                    HashMap::from([("Tmdb".into(), "222".into()), ("Tvdb".into(), id.into())])
                }
                _ => HashMap::from([("Tmdb".into(), id.into())]),
            };
            Ok(MetadataResult {
                title: Some(format!("{} #{id}", self.name())),
                provider_ids,
                ..Default::default()
            })
        }

        async fn get_images(&self, _: &str, _: MediaType) -> AppResult<Vec<RemoteImageResult>> {
            Ok(Vec::new())
        }

        async fn get_episode_catalog(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> AppResult<Vec<EpisodeCatalogEntry>> {
            match self.name() {
                "TheMovieDb" => Err(AppError::BadGateway("Season lookup failed".into())),
                _ => Ok(vec![EpisodeCatalogEntry::default(); 2]),
            }
        }
    }

    #[tokio::test]
    async fn tvdb_first_title_hit_cannot_redirect_stored_tmdb_lookup() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let mut row = sample_row("Movie");
        row.provider_ids = json!({"TMDB": "111"});
        let options = ScrapeOptions {
            reuse_existing_canonical: true,
            metadata_fetchers_configured: true,
            ..Default::default()
        };
        let mut session = ScrapeSession {
            pool: &pool,
            item_id: row.id,
            row: &row,
            name: &row.name,
            item_type: "Movie",
            media_type: MediaType::Movie,
            media_path: None,
            local_image_paths: &[],
            cache_dir: Path::new("."),
            lang: "en",
            proxy_url: None,
            options: &options,
            collection_provider: None,
            has_image_providers: false,
            tvdb_available: true,
            allow_dedup_reuse: true,
            provider_guard: None,
        };
        let tvdb = ScrapeSource {
            name: "TheTvDb",
            priority: 1,
            provider: &FixtureProvider("TheTvDb"),
        };
        let tmdb = ScrapeSource {
            name: "TheMovieDb",
            priority: 2,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let mut identity =
            IdentityResolution::new(&row.provider_ids, None, None, "Movie", &options);
        let mut results = Vec::new();
        let outcome = session
            .resolve_providers(
                &[&tvdb, &tmdb],
                Some(2010),
                &mut identity,
                &mut results,
                &[],
            )
            .await?;
        assert!(outcome.is_none());
        assert_eq!(results.len(), 1);
        let merged = merge(&results);
        assert_eq!(merged.title.as_deref(), Some("TheMovieDb #111"));
        assert_eq!(merged.provider_ids["Tmdb"], "111");
        assert!(!identity.ids.contains_key("Tvdb"));
        Ok(())
    }

    #[tokio::test]
    async fn manual_child_identify_promotes_tmdb_and_tvdb_lookup_keys() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let options = ScrapeOptions {
            read_local_metadata: false,
            replace_metadata: true,
            ..Default::default()
        };
        for (kind, media_type, external_id, episode) in [
            ("Season", MediaType::Season, "42:1", None),
            ("Episode", MediaType::Episode, "42:1:2", Some(2)),
        ] {
            for provider in ["Tmdb", "Tvdb"] {
                let mut stored = json!({ (provider): external_id });
                if provider == "Tmdb" {
                    stored["TmdbSeries"] = json!("42");
                }
                let mut identity = IdentityResolution::new(&stored, None, None, kind, &options);
                assert!(identity.is_anchored());
                assert!(!identity.ids.contains_key(provider));
                let lookup = identity
                    .lookup_key(&pool, 1, media_type, provider)
                    .await?
                    .unwrap();
                assert_eq!(lookup.external_id(), external_id);
                let mut detail = MetadataResult {
                    season_number: Some(2),
                    episode_number: episode,
                    provider_ids: provider_ids_json_to_map(&stored),
                    ..Default::default()
                };
                detail.provider_ids.insert(provider.into(), "98765".into());
                assert!(!identity.accept(&lookup, &detail));
                assert!(!identity.replaces_bindings());
                detail.season_number = Some(1);
                assert!(identity.accept(&lookup, &detail));
                assert!(identity.replaces_bindings());
                assert_eq!(identity.ids[provider], "98765");
                detail.provider_ids.insert(provider.into(), "222".into());
                assert!(!identity.accept(&lookup, &detail));
                assert_eq!(identity.ids[provider], "98765");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cross_provider_child_ids_do_not_redirect_the_second_lookup() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let mut identity = IdentityResolution::new(
            &json!({"Tmdb":"42:1:2", "TmdbSeries":"42", "Tvdb":"73:1:2"}),
            None,
            None,
            "Episode",
            &ScrapeOptions::default(),
        );
        let mut detail = MetadataResult {
            season_number: Some(1),
            episode_number: Some(2),
            provider_ids: HashMap::from([
                ("Tmdb".into(), "111".into()),
                ("Tvdb".into(), "222".into()),
            ]),
            ..Default::default()
        };
        for (provider, expected) in [("Tmdb", "42:1:2"), ("Tvdb", "73:1:2")] {
            let lookup = identity
                .lookup_key(&pool, 1, MediaType::Episode, provider)
                .await?
                .unwrap();
            assert_eq!(lookup.external_id(), expected);
            assert!(identity.accept(&lookup, &detail));
            detail.provider_ids.insert("Tmdb".into(), "333".into());
            assert!(!identity.accept(&lookup, &detail));
            detail.provider_ids.insert("Tmdb".into(), "111".into());
        }
        Ok(())
    }

    #[test]
    fn manual_identify_keeps_selected_id_until_explicit_title_reset() {
        let stored = json!({"Tmdb": "222"});
        let path = Some(Path::new("/movies/Film [tmdbid-111].mkv"));
        let manual = ScrapeOptions {
            read_local_metadata: false,
            replace_metadata: true,
            ..Default::default()
        };
        let refresh = ScrapeOptions {
            read_local_metadata: true,
            ..Default::default()
        };
        for options in [&manual, &refresh] {
            let identity = IdentityResolution::new(&stored, None, path, "Movie", options);
            assert!(!identity.replace_stored);
            assert_eq!(identity.ids["Tmdb"], "222");
        }
        let reset = ScrapeOptions {
            force_title_search: true,
            ..refresh
        };
        let mut identity = IdentityResolution::new(&stored, None, path, "Movie", &reset);
        assert!(identity.replace_stored);
        assert!(!identity.is_anchored());
        let corrected = MetadataResult {
            provider_ids: HashMap::from([("Tmdb".into(), "333".into())]),
            ..Default::default()
        };
        let lookup = ProviderLookup::Search {
            external_id: "333".into(),
            evidence: corrected.provider_ids.clone(),
        };
        assert!(identity.accept(&lookup, &corrected));
        assert_eq!(identity.ids["Tmdb"], "333");
    }

    #[test]
    fn search_needs_positive_corroboration_and_no_conflicting_alias() {
        let mut identity = IdentityResolution::new(
            &json!({"Tmdb": "111", "Imdb": "tt42"}),
            None,
            None,
            "Movie",
            &ScrapeOptions::default(),
        );
        let lookup = ProviderLookup::Search {
            external_id: "77".into(),
            evidence: HashMap::from([("Tvdb".into(), "77".into())]),
        };
        let mut detail = MetadataResult {
            provider_ids: HashMap::from([("Tvdb".into(), "77".into())]),
            ..Default::default()
        };
        assert!(!identity.accept(&lookup, &detail));
        detail.provider_ids.insert("Imdb".into(), "tt42".into());
        detail.provider_ids.insert("Tmdb".into(), "222".into());
        assert!(!identity.accept(&lookup, &detail));
        detail.provider_ids.insert("Tmdb".into(), "111".into());
        assert!(identity.accept(&lookup, &detail));
        assert_eq!(identity.ids["Tvdb"], "77");
    }

    #[test]
    fn bangumi_and_tmdb_searches_complement_each_other_in_both_orders() {
        // Order 1: Bangumi first, then TMDB search
        let mut bangumi_first = IdentityResolution::new(
            &json!({"Bangumi": "400602"}),
            None,
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        let tmdb_lookup = ProviderLookup::Search {
            external_id: "209867".into(),
            evidence: HashMap::from([("Tmdb".into(), "209867".into())]),
        };
        let tmdb_detail = MetadataResult {
            provider_ids: HashMap::from([
                ("Tmdb".into(), "209867".into()),
                ("Imdb".into(), "tt22248376".into()),
            ]),
            ..Default::default()
        };
        assert!(bangumi_first.accept(&tmdb_lookup, &tmdb_detail));
        assert_eq!(bangumi_first.ids["Bangumi"], "400602");
        assert_eq!(bangumi_first.ids["Tmdb"], "209867");

        // Once both families are present, an uncorroborated TVDB search is still rejected
        let uncorroborated_tvdb = ProviderLookup::Search {
            external_id: "99999".into(),
            evidence: HashMap::from([("Tvdb".into(), "99999".into())]),
        };
        let tvdb_detail = MetadataResult {
            provider_ids: HashMap::from([("Tvdb".into(), "99999".into())]),
            ..Default::default()
        };
        assert!(!bangumi_first.accept(&uncorroborated_tvdb, &tvdb_detail));

        // Order 2: TMDB first, then Bangumi search
        let mut tmdb_first = IdentityResolution::new(
            &json!({"Tmdb": "209867", "Imdb": "tt22248376"}),
            None,
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        let bgm_lookup = ProviderLookup::Search {
            external_id: "400602".into(),
            evidence: HashMap::from([("Bangumi".into(), "400602".into())]),
        };
        let bgm_detail = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "400602".into())]),
            ..Default::default()
        };
        assert!(tmdb_first.accept(&bgm_lookup, &bgm_detail));
        assert_eq!(tmdb_first.ids["Tmdb"], "209867");
        assert_eq!(tmdb_first.ids["Bangumi"], "400602");

        // Conflicting Bangumi ID is still rejected
        let conflicting_bgm = ProviderLookup::Search {
            external_id: "111111".into(),
            evidence: HashMap::from([("Bangumi".into(), "111111".into())]),
        };
        let conflicting_detail = MetadataResult {
            provider_ids: HashMap::from([("Bangumi".into(), "111111".into())]),
            ..Default::default()
        };
        assert!(!tmdb_first.accept(&conflicting_bgm, &conflicting_detail));
    }

    #[tokio::test]
    async fn corrected_series_nfo_cannot_reacquire_stored_tvdb_id() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let nfo = MetadataResult {
            provider_ids: HashMap::from([("Tmdb".into(), "222".into())]),
            ..Default::default()
        };
        let identity = IdentityResolution::new(
            &json!({"Tmdb": "111", "Tvdb": "77"}),
            Some(&nfo),
            None,
            "Series",
            &ScrapeOptions::default(),
        );
        assert!(identity.replace_stored);
        assert_eq!(identity.ids["Tmdb"], "222");
        let key = identity
            .lookup_key(&pool, 1, MediaType::Series, "Tvdb")
            .await?;
        assert!(key.is_none());
        let artwork = image_external_id(&pool, 1, MediaType::Series, "TheTvDb", &nfo).await?;
        assert!(artwork.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_catalogs_never_reach_database_replacement() -> anyhow::Result<()> {
        let pool = closed_pool().await?;
        let tmdb = ScrapeSource {
            name: "TheMovieDb",
            priority: 1,
            provider: &FixtureProvider("TheMovieDb"),
        };
        let tvdb = ScrapeSource {
            name: "TheTvDb",
            priority: 2,
            provider: &FixtureProvider("TheTvDb"),
        };
        let series = MetadataResult {
            provider_ids: HashMap::from([
                ("Tmdb".into(), "111".into()),
                ("Tvdb".into(), "77".into()),
            ]),
            ..Default::default()
        };
        persist_series_episode_catalog(&pool, 1, &[&tmdb, &tvdb], &series, "en").await?;
        let invalid = EpisodeCatalogEntry {
            season_number: -1,
            ..Default::default()
        };
        assert!(catalog_for_replacement(vec![EpisodeCatalogEntry::default(), invalid]).is_err());
        assert!(catalog_for_replacement(Vec::new())?.is_empty());
        assert!(catalog_for_replacement(vec![EpisodeCatalogEntry::default()]).is_ok());
        Ok(())
    }

    #[test]
    fn entity_completeness_respects_refresh_flags_artwork_and_crosswalk() {
        let mut row = sample_row("Movie");
        let mut opts = ScrapeOptions::default();

        // Manual refresh default (`reuse_existing_canonical = false`) must never skip
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.reuse_existing_canonical = true;

        // Complete Movie with Primary poster & no TVDB available
        assert!(entity_metadata_is_complete(&row, &opts, true, false));

        // Forced refresh flags must never short-circuit
        opts.replace_metadata = true;
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.replace_metadata = false;
        opts.fill_missing_only = true;
        assert!(!entity_metadata_is_complete(&row, &opts, true, false));
        opts.fill_missing_only = false;

        // Movie missing TVDB crosswalk when TVDB is available & enabled -> incomplete
        assert!(!entity_metadata_is_complete(&row, &opts, true, true));
        // Once TVDB ID is present -> complete
        row.provider_ids = json!({ "Tmdb": "27205", "Tvdb": "999" });
        assert!(entity_metadata_is_complete(&row, &opts, true, true));

        // Step-3 interrupted stub (provider IDs only, no overview/external_urls/etc.) -> incomplete
        let mut stub = sample_row("Movie");
        stub.overview = None;
        stub.community_rating = None;
        stub.genres = json!([]);
        stub.external_urls = json!([]);
        assert!(!entity_metadata_is_complete(&stub, &opts, false, false));

        // Movie missing Primary image when remote image providers exist -> incomplete
        let mut no_poster = sample_row("Movie");
        no_poster.image_tags = json!({});
        assert!(!entity_metadata_is_complete(&no_poster, &opts, true, false));
        // Without remote image providers, NFO-scraped movie without poster IS complete
        assert!(entity_metadata_is_complete(&no_poster, &opts, false, false));

        // Episode without still image is still considered complete after Step-5 scrape
        let mut ep = sample_row("Episode");
        ep.image_tags = json!({});
        assert!(entity_metadata_is_complete(&ep, &opts, true, true));
    }

    #[test]
    fn conflicting_provider_id_detection_catches_mismatches() {
        let existing = json!({ "Tmdb": "27205", "Imdb": "tt1375666" });
        let matching = HashMap::from([("Tmdb".to_string(), "27205".to_string())]);
        assert!(!has_conflicting_provider_id(&existing, &matching));

        let conflicting = HashMap::from([("Tmdb".to_string(), "157336".to_string())]);
        assert!(has_conflicting_provider_id(&existing, &conflicting));

        let complementary = HashMap::from([("Tvdb".to_string(), "81189".to_string())]);
        assert!(!has_conflicting_provider_id(&existing, &complementary));
    }

    #[test]
    fn clean_title_and_year_strips_provider_id_tags() {
        assert_eq!(
            clean_title_and_year("Inception (2010) [tmdbid-27205] {imdb-tt1375666}"),
            ("Inception".to_string(), Some(2010))
        );
    }

    #[tokio::test]
    async fn single_flight_serializes_same_key_and_prunes_after_drop() {
        let gate = Arc::new(ScrapeSingleFlight::new());
        let g1 = gate.lock("movie:27205").await;
        assert_eq!(gate.live_entries(), 1);

        let gate_clone = Arc::clone(&gate);
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered_clone = Arc::clone(&entered);
        let waiter = tokio::spawn(async move {
            let _g2 = gate_clone.lock("movie:27205").await;
            entered_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        assert!(!entered.load(std::sync::atomic::Ordering::SeqCst));

        drop(g1);
        waiter.await.unwrap();
        assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(gate.live_entries(), 0);
    }

    #[tokio::test]
    async fn compute_tag_uses_content_hash_and_detects_byte_changes() {
        let dir = std::env::temp_dir().join(format!("linlang-tag-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file = dir.join("poster.jpg");
        tokio::fs::write(&file, b"poster-bytes-v1").await.unwrap();
        let tag_v1 = compute_tag(&file).await;

        // Rewriting identical bytes (even with a newer mtime) produces the same tag.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        tokio::fs::write(&file, b"poster-bytes-v1").await.unwrap();
        let tag_v1_rewritten = compute_tag(&file).await;
        assert_eq!(tag_v1, tag_v1_rewritten);

        // Changing image bytes produces a new content hash tag.
        tokio::fs::write(&file, b"poster-bytes-v2").await.unwrap();
        let tag_v2 = compute_tag(&file).await;
        assert_ne!(tag_v1, tag_v2);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn staged_no_clobber_artwork_write_publishes_atomically_and_preserves_existing() {
        let dir = std::env::temp_dir().join(format!("linlang-art-write-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let dest = dir.join("poster.jpg");

        write_artwork_copy(&dest, b"initial-artwork-bytes", false).await;
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"initial-artwork-bytes"
        );
        assert!(emby_scanner::is_recent_linlang_self_write_sync(&dest));

        // Second no-clobber write must leave existing bytes untouched and leave no staging temp files.
        write_artwork_copy(&dest, b"replacement-bytes", false).await;
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"initial-artwork-bytes"
        );
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["poster.jpg"]);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
