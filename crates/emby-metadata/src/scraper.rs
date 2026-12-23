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
use std::sync::{Arc, LazyLock, Mutex, Weak};

use futures_util::{StreamExt, stream};
use sqlx::PgPool;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::images::{StoredImageBlob, download_image};
use crate::merge::merge;
use crate::provider::{
    EpisodeCatalogEntry, MediaType, MetadataProvider, MetadataResult, MetadataSearchQuery,
    PersonInfo, RemoteImageResult, shared_http_client,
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
    people::{PersonStub, claim_metadata_refreshes, complete_metadata_refresh, upsert_stubs},
};
use emby_scanner::nfo_writer::{NfoWriteActor, NfoWriteData, nfo_path_for_media_item, write_nfo};
use emby_scanner::provider_ids::{
    extract_provider_ids_from_path, replace_separator_dots, strip_provider_id_tags,
};

/// Process-wide single-flight lock table preventing redundant concurrent scrapes
/// of the same logical work.
///
/// Strict 2-level DAG order (AB-BA deadlock impossible):
/// - Level 1: `entity:{entity_id}` (acquired once at scrape entry)
/// - Level 2: `provider:{library_id}:{item_type}:{provider}:{external_id}` (at most one per scrape)
#[derive(Default)]
pub struct ScrapeSingleFlight {
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl ScrapeSingleFlight {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map.len() > 1024 {
                map.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        mutex.lock_owned().await
    }

    #[cfg(test)]
    fn live_entries(&self) -> usize {
        let mut map = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, weak| weak.strong_count() > 0);
        map.len()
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
    let Some(existing_obj) = existing.as_object() else {
        return false;
    };
    for provider in ["Tmdb", "Tvdb", "Imdb"] {
        let existing_val = existing_obj.iter().find_map(|(k, v)| {
            k.eq_ignore_ascii_case(provider)
                .then(|| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .flatten()
        });
        let incoming_val = incoming.iter().find_map(|(k, v)| {
            k.eq_ignore_ascii_case(provider)
                .then(|| {
                    let trimmed = v.trim();
                    (!trimmed.is_empty()).then_some(trimmed)
                })
                .flatten()
        });
        if let (Some(a), Some(b)) = (existing_val, incoming_val)
            && !a.eq_ignore_ascii_case(b)
        {
            return true;
        }
    }
    false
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
    let has_trusted_identity = ["Tmdb", "Tvdb", "Imdb"].iter().any(|provider| {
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
    if wants_remote_primary && !row.r#type.eq_ignore_ascii_case("Episode") {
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
            .any(|name| source_name_matches("TheTvDb", name));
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
    /// 媒体库级国家/地区代码（来自 MetadataCountryCode，决定分级地区）。
    pub metadata_country_code: Option<String>,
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
        let (image_fetcher_order, image_fetchers_configured) = type_options
            .map(|opts| configured_fetcher_order(opts, "ImageFetcherOrder", "ImageFetchers"))
            .unwrap_or_default();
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
        let metadata_country_code = lib_opts
            .get("MetadataCountryCode")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_ascii_uppercase());
        let min_collection_items = lib_opts
            .get("MinCollectionItems")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(2)
            .clamp(1, 50);

        Self {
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
            metadata_country_code,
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

/// Shared factory for TMDB / TVDB / FanArt providers wired to the process-wide
/// `AppState` rate limiters and TVDB token cache.
#[derive(Clone, Default)]
pub struct ProviderBundle {
    pub tmdb: Option<Arc<crate::tmdb::TmdbProvider>>,
    pub tvdb: Option<Arc<crate::tvdb::TvdbProvider>>,
    pub fanart: Option<Arc<crate::fanart::FanartProvider>>,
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
                    .with_shared_rate_limiter(state.tmdb_semaphore.clone())
                    .with_language(language)
                    .with_country(country_code),
            )
        });
        let tvdb = emby_core::state::non_empty_config_value(rt.tvdb_api_key.clone()).map(|key| {
            Arc::new(
                crate::tvdb::TvdbProvider::with_proxy(key, 3, proxy_url)
                    .with_shared_rate_limiter(state.tvdb_semaphore.clone())
                    .with_shared_token(state.tvdb_token.clone()),
            )
        });
        let fanart =
            emby_core::state::non_empty_config_value(rt.fanart_api_key.clone()).map(|key| {
                Arc::new(
                    crate::fanart::FanartProvider::with_proxy(key, 3, proxy_url)
                        .with_shared_rate_limiter(state.fanart_semaphore.clone()),
                )
            });
        Self { tmdb, tvdb, fanart }
    }

    pub fn scrape_sources(&self) -> Vec<ScrapeSource<'_>> {
        let mut sources = Vec::with_capacity(3);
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
        sources
    }
}

/// 完整刮削流程，支持多刮削源、NFO 读写与图片下载。
///
/// - `providers`: 按优先级排列的刮削源列表（priority 越小越优先）
/// - `media_path`: 本地条目文件路径（用于读写 NFO、本地图片匹配）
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
    cache_dir: &Path,
    language: Option<&str>,
    proxy_url: Option<&str>,
    options: &ScrapeOptions,
) -> anyhow::Result<ScrapeOutcome> {
    let mut item_id = item_id;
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
        && !options.force_title_search
        && !options.fill_missing_only;

    // Level-1 single-flight guard on the initial entity prevents concurrent
    // same-folder / same-episode versions from racing remote scrapes.
    let _entity_single_flight_guard = if allow_dedup_reuse {
        Some(
            GLOBAL_SCRAPE_SINGLE_FLIGHT
                .lock(&format!("entity:{}", initial_row.entity_id))
                .await,
        )
    } else {
        None
    };

    // ── Step 1: 读取 NFO（priority=0，最高优先级）与路径 Provider ID 标记 ──
    let mut all_results: Vec<(u32, MetadataResult)> = Vec::new();

    if options.read_local_metadata {
        let discovered_nfo = nfo_path
            .map(Path::to_path_buf)
            .or_else(|| media_path.map(|path| nfo_path_for_media_item(path, item_type)));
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

    let ordered_providers = order_sources(
        providers,
        &options.metadata_fetcher_order,
        !options.metadata_fetchers_configured,
    );
    let image_providers_preview = order_sources(
        providers,
        &options.image_fetcher_order,
        !options.image_fetchers_configured,
    );
    let has_image_providers = !image_providers_preview.is_empty();
    let tvdb_available = ordered_providers
        .iter()
        .any(|src| src.name == "TheTvDb" && src.provider.supports(media_type));

    // Reload after acquiring the Level-1 entity lock so a sibling that finished
    // scraping while we waited is observed immediately.
    let current_row = match emby_db::repo::items::get_by_id(pool, item_id).await? {
        Some(row) => row,
        None => return Ok(ScrapeOutcome::NoMatch),
    };

    // Single unified identity-source hierarchy shared across Checkpoint 0,
    // Checkpoint 1a, Checkpoint 2, and Step 2 remote provider queries:
    //   1. Explicit local NFO (when `read_local_metadata`)
    //   2. Stored DB identity on `current_row` (unless `force_title_search`)
    //   3. Passive filename/folder `[tmdbid-...]` tag (only when
    //      `read_local_metadata && !force_title_search && !replace_metadata`
    //      AND neither NFO nor DB already supplies a trusted identity — so an
    //      explicit NFO with IMDb or manual Identify in DB is NEVER inverted
    //      by a passive folder/filename `[tmdbid-...]` tag!)
    let nfo_provider_ids: HashMap<String, String> = all_results
        .first()
        .map(|(_, r)| r.provider_ids.clone())
        .unwrap_or_default();
    let stored_db_provider_ids: HashMap<String, String> = if options.force_title_search {
        HashMap::new()
    } else {
        provider_ids_json_to_map(&current_row.provider_ids)
    };
    let has_trusted_id = |map: &HashMap<String, String>| {
        ["Tmdb", "Tvdb", "Imdb"].iter().any(|provider| {
            map.iter()
                .any(|(k, v)| k.eq_ignore_ascii_case(provider) && !v.trim().is_empty())
        })
    };
    let has_higher_source_trusted_identity =
        has_trusted_id(&nfo_provider_ids) || has_trusted_id(&stored_db_provider_ids);
    let path_provider_ids: HashMap<String, String> = if options.read_local_metadata
        && !options.force_title_search
        && !options.replace_metadata
        && !has_higher_source_trusted_identity
        && let Some(path) = media_path
    {
        extract_provider_ids_from_path(path, item_type)
    } else {
        HashMap::new()
    };
    let nfo_conflicts_with_stored =
        has_conflicting_provider_id(&current_row.provider_ids, &nfo_provider_ids);
    let mut local_provider_ids = nfo_provider_ids.clone();
    if !nfo_conflicts_with_stored {
        for (provider, id) in &stored_db_provider_ids {
            local_provider_ids
                .entry(provider.clone())
                .or_insert_with(|| id.clone());
        }
    }
    for (provider, id) in &path_provider_ids {
        local_provider_ids
            .entry(provider.clone())
            .or_insert_with(|| id.clone());
    }

    if current_row.is_locked() {
        return Ok(ScrapeOutcome::SkippedLocked);
    }

    // ── Checkpoint 0: 当前绑定的实体已经完整刮削（如：同目录电影 / 同集多版本）──
    if allow_dedup_reuse
        && !has_conflicting_provider_id(&current_row.provider_ids, &local_provider_ids)
        && entity_metadata_is_complete(&current_row, options, has_image_providers, tvdb_available)
    {
        apply_local_images_if_any(pool, item_id, media_type, media_path, local_image_paths).await?;
        info!(
            item_id = %item_id,
            entity_id = %current_row.entity_id,
            name = %name,
            "Skipping redundant remote scrape: attached canonical entity is already complete"
        );
        return Ok(ScrapeOutcome::ReusedExisting);
    }

    // Level-2 single-flight guard (at most ONE per scrape; strictly after Level-1).
    let mut _provider_single_flight_guard: Option<tokio::sync::OwnedMutexGuard<()>> = None;

    // ── Checkpoint 1: 远端刮削前提前绑定（NFO / 路径 [tmdbid-...] / 剧集 S/E 坐标）──
    if allow_dedup_reuse {
        let local_candidates: Vec<(&'static str, String)> = ["Tmdb", "Tvdb", "Imdb"]
            .into_iter()
            .filter_map(|provider| {
                let value = local_provider_ids.iter().find_map(|(k, v)| {
                    k.eq_ignore_ascii_case(provider)
                        .then(|| v.trim())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_ascii_lowercase())
                })?;
                Some((
                    match provider {
                        "Tmdb" => "tmdb",
                        "Tvdb" => "tvdb",
                        _ => "imdb",
                    },
                    value,
                ))
            })
            .collect();

        if let Some((primary_provider, primary_ext_id)) = local_candidates.first() {
            let lock_key = format!(
                "provider:{}:{}:{}:{}",
                current_row.library_id, item_type, primary_provider, primary_ext_id
            );
            _provider_single_flight_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&lock_key).await);

            for (provider, ext_id) in &local_candidates {
                if let Some(target_row) = find_canonical_entity_row_by_provider(
                    pool,
                    current_row.library_id,
                    item_type,
                    provider,
                    ext_id,
                )
                .await?
                    && let Some(outcome) = try_reuse_canonical_target(
                        pool,
                        item_id,
                        current_row.entity_id,
                        &target_row,
                        &local_provider_ids,
                        None,
                        media_type,
                        media_path,
                        local_image_paths,
                        options,
                        has_image_providers,
                        tvdb_available,
                        name,
                        &format!("local {provider}:{ext_id}"),
                    )
                    .await?
                {
                    return Ok(outcome);
                }
            }
        } else if media_type == MediaType::Episode
            && let (Some(series_id), Some(season_number), Some(episode_number)) = (
                current_row.series_id,
                current_row.parent_index_number,
                current_row.index_number,
            )
        {
            let lock_key = format!(
                "provider:{}:Episode:hierarchy:{}:s{}:e{}",
                current_row.library_id, series_id, season_number, episode_number
            );
            _provider_single_flight_guard = Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&lock_key).await);
            if let Some(target_row) = find_scraped_episode_by_hierarchy(
                pool,
                current_row.library_id,
                series_id,
                season_number,
                episode_number,
            )
            .await?
            {
                let target_ids = provider_ids_json_to_map(&target_row.provider_ids);
                if let Some(outcome) = try_reuse_canonical_target(
                    pool,
                    item_id,
                    current_row.entity_id,
                    &target_row,
                    &target_ids,
                    Some((series_id, season_number, episode_number)),
                    media_type,
                    media_path,
                    local_image_paths,
                    options,
                    has_image_providers,
                    tvdb_available,
                    name,
                    "episode hierarchy coordinates",
                )
                .await?
                {
                    return Ok(outcome);
                }
            }
        }
    }

    // ── Step 2: 按优先级顺序调用各 provider ──────────────────────────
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

    let mut last_provider_error: Option<String> = None;
    for (source_index, src) in ordered_providers.iter().enumerate() {
        if !src.provider.supports(media_type) {
            continue;
        }
        if matches!(src.name, "FanArt" | "Fanart" | "fanart.tv") {
            continue;
        }

        // Identity priority: NFO / earlier provider results > stored DB IDs >
        // passive filename/folder tags. This guarantees manual Identify and
        // stored identities are never overridden by stale path tags.
        let mut discovered_provider_ids: HashMap<String, String> = HashMap::new();
        for (_, result) in &all_results {
            for (provider, id) in &result.provider_ids {
                if !id.trim().is_empty() {
                    discovered_provider_ids
                        .entry(provider.clone())
                        .or_insert_with(|| id.clone());
                }
            }
        }
        if !nfo_conflicts_with_stored {
            for (provider, id) in &existing_provider_ids {
                if !id.trim().is_empty() {
                    discovered_provider_ids
                        .entry(provider.clone())
                        .or_insert_with(|| id.clone());
                }
            }
        }
        for (provider, id) in &path_provider_ids {
            if !id.trim().is_empty() {
                discovered_provider_ids
                    .entry(provider.clone())
                    .or_insert_with(|| id.clone());
            }
        }

        // 如果 NFO / 已有 DB 身份 / 路径标记里有该 provider 的 ID，直接用 ID 获取（跳过搜索）
        let provider_key = match src.name {
            "TheMovieDb" => match media_type {
                MediaType::Season | MediaType::Episode => {
                    if let Some(id) = discovered_provider_ids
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
                    if let Some(id) = discovered_provider_ids.get("Tmdb").cloned() {
                        Some(id)
                    } else {
                        tmdb_hierarchy_provider_key(pool, item_id, media_type).await?
                    }
                }
            },
            "TheTvDb" => {
                if let Some(id) = discovered_provider_ids.get("Tvdb").cloned() {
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
                    last_provider_error = Some(format!("{} get_metadata failed: {e}", src.name));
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
                include_adult: options.enable_adult_metadata,
                ..Default::default()
            };
            match src.provider.search(&query).await {
                Ok(results) => {
                    if let Some(first) = results.into_iter().next() {
                        info!(
                            "'{}' → {} #{} '{}'",
                            name, src.name, first.external_id, first.name
                        );
                        // ── Checkpoint 2: 搜索命中后、拉取详情与图片前短路 ──
                        if allow_dedup_reuse
                            && !remote_provider_resolved
                            && let Some((normalized_provider, pascal_provider)) = match src.name {
                                "TheMovieDb" => Some(("tmdb", "Tmdb")),
                                "TheTvDb" => Some(("tvdb", "Tvdb")),
                                _ => None,
                            }
                        {
                            let normalized_ext_id = first.external_id.trim().to_ascii_lowercase();
                            if _provider_single_flight_guard.is_none()
                                && !normalized_ext_id.is_empty()
                            {
                                let lock_key = format!(
                                    "provider:{}:{}:{}:{}",
                                    current_row.library_id,
                                    item_type,
                                    normalized_provider,
                                    normalized_ext_id
                                );
                                _provider_single_flight_guard =
                                    Some(GLOBAL_SCRAPE_SINGLE_FLIGHT.lock(&lock_key).await);
                            }
                            if let Some(target_row) = find_canonical_entity_row_by_provider(
                                pool,
                                current_row.library_id,
                                item_type,
                                normalized_provider,
                                &normalized_ext_id,
                            )
                            .await?
                            {
                                let mut candidate_incoming = local_provider_ids.clone();
                                candidate_incoming
                                    .entry(pascal_provider.to_string())
                                    .or_insert_with(|| first.external_id.clone());
                                if let Some(outcome) = try_reuse_canonical_target(
                                    pool,
                                    item_id,
                                    current_row.entity_id,
                                    &target_row,
                                    &candidate_incoming,
                                    None,
                                    media_type,
                                    media_path,
                                    local_image_paths,
                                    options,
                                    has_image_providers,
                                    tvdb_available,
                                    name,
                                    &format!("search {normalized_provider}:{}", first.external_id),
                                )
                                .await?
                                {
                                    return Ok(outcome);
                                }
                            }
                        }
                        match src
                            .provider
                            .get_metadata(&first.external_id, media_type, Some(lang))
                            .await
                        {
                            Ok(m) => Some(m),
                            Err(emby_core::error::AppError::NotFound(message)) => {
                                debug!(
                                    "{} has no metadata for '{}' (id={}): {}",
                                    src.name, name, first.external_id, message
                                );
                                None
                            }
                            Err(e) => {
                                warn!("{} get_metadata failed: {e}", src.name);
                                last_provider_error =
                                    Some(format!("{} get_metadata failed: {e}", src.name));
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
                    last_provider_error = Some(format!("{} search failed: {e}", src.name));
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
        // against its provisional entity, while existing metadata & artwork
        // remain untouched even during forced refreshes.
        let (mut image_tags_map, mut backdrop_tag_values) =
            existing_image_tags(pool, item_id).await?;
        let had_images = (image_tags_map.len(), backdrop_tag_values.len());
        apply_local_images(
            pool,
            item_id,
            media_type,
            media_path,
            local_image_paths,
            &mut image_tags_map,
            &mut backdrop_tag_values,
        )
        .await;
        debug!("No metadata found for '{}'", name);
        if (image_tags_map.len(), backdrop_tag_values.len()) == had_images {
            if let Some(error) = last_provider_error {
                return Err(anyhow::anyhow!(error));
            }
            return Ok(ScrapeOutcome::NoMatch);
        }
        info!("Imported local images for '{}'", name);
        return Ok(ScrapeOutcome::Updated {
            tmdb_collection_id: None,
            tmdb_collection_name: None,
        });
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
    let replace_provider_ids = nfo_conflicts_with_stored || options.force_title_search;
    item_id = update_metadata(
        pool,
        item_id,
        &MediaItemUpdate {
            provider_ids: Some(provider_ids_json.clone()),
            replace_provider_ids,
            ..Default::default()
        },
    )
    .await?;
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
    let image_entity_id = existing_row.entity_id;

    // Metadata-only refreshes preserve cached artwork. For `replace_images`,
    // keep the existing DB rows intact until fresh artwork downloads succeed so
    // an upstream failure never leaves the item without posters or backdrops.
    let (mut image_tags_map, mut backdrop_tag_values) = if options.replace_images {
        (HashMap::new(), Vec::new())
    } else {
        existing_image_tags(pool, item_id).await?
    };
    let mut staged_images = Vec::new();

    if !options.replace_images {
        apply_local_images(
            pool,
            item_id,
            media_type,
            media_path,
            local_image_paths,
            &mut image_tags_map,
            &mut backdrop_tag_values,
        )
        .await;
    }

    // ── Step 4: 写入本地图片，并用远端图片补齐缺失类型 ────────────────
    let client = build_http_client(proxy_url)?;
    let image_lang = options.preferred_image_language.as_deref().unwrap_or(lang);
    let image_providers = order_sources(
        providers,
        &options.image_fetcher_order,
        !options.image_fetchers_configured,
    );
    let mut downloaded_backdrop_urls: HashSet<String> = HashSet::new();
    for src in &image_providers {
        if image_requirements_satisfied(&image_tags_map, &backdrop_tag_values, options) {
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

        for image_type in ["Primary", "Logo", "Thumb", "Banner", "Disc", "Art"] {
            if options.image_limit(image_type) == 0 || image_tags_map.contains_key(image_type) {
                continue;
            }
            let min_width = options.image_min_width(image_type);
            if let Some(img) = best_remote_image(&images, image_type, image_lang, min_width) {
                match download_image(&client, &img.url, cache_dir).await {
                    Ok(stored) => {
                        if options.save_artwork_into_media_folders {
                            save_local_artwork_copy(
                                media_path,
                                item_type,
                                image_type,
                                0,
                                &stored.path,
                                &stored.format,
                                options.replace_images,
                            )
                            .await;
                        }
                        if options.replace_images {
                            staged_images.push(stage_image(image_type, 0, &stored, img));
                            image_tags_map.insert(image_type.to_string(), stored.tag);
                        } else if let Err(error) = upsert_image(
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

        let backdrop_limit = options.image_limit("Backdrop");
        if backdrop_tag_values.len() < backdrop_limit {
            let min_width = options.image_min_width("Backdrop");
            let candidates = ranked_remote_images(&images, "Backdrop", image_lang, min_width);
            for img in candidates {
                if backdrop_tag_values.len() >= backdrop_limit {
                    break;
                }
                if !downloaded_backdrop_urls.insert(img.url.clone()) {
                    continue;
                }
                match download_image(&client, &img.url, cache_dir).await {
                    Ok(stored) => {
                        if backdrop_tag_values.contains(&stored.tag) {
                            continue;
                        }
                        let next_index = i32::try_from(backdrop_tag_values.len()).unwrap_or(0);
                        if options.save_artwork_into_media_folders {
                            save_local_artwork_copy(
                                media_path,
                                item_type,
                                "Backdrop",
                                next_index,
                                &stored.path,
                                &stored.format,
                                options.replace_images,
                            )
                            .await;
                        }
                        if options.replace_images {
                            staged_images.push(stage_image("Backdrop", next_index, &stored, img));
                            backdrop_tag_values.push(stored.tag);
                        } else if let Err(error) = upsert_image(
                            pool,
                            image_entity_id,
                            "Backdrop",
                            next_index,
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

    if !staged_images.is_empty() {
        let removed_paths =
            emby_db::repo::images::replace_entity_images(pool, image_entity_id, &staged_images)
                .await?;
        if let Err(error) =
            crate::images::remove_unreferenced_image_paths(pool, cache_dir, &removed_paths).await
        {
            warn!(%error, "Cannot remove replaced item artwork after commit");
        }
    }

    // ── Step 5: 构建数据库更新 ────────────────────────────────────────
    let external_urls = build_external_urls(&merged, media_type);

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

    let genres_val = serde_json::to_value(&merged.genres).unwrap_or(serde_json::json!([]));
    let studios_val = serde_json::to_value(&merged.studios).unwrap_or(serde_json::json!([]));
    let tags_val = serde_json::to_value(&merged.tags).unwrap_or(serde_json::json!([]));

    let premiere_date = parse_metadata_date(merged.premiere_date.as_deref());
    let end_date = parse_metadata_date(merged.end_date.as_deref());
    let run_time_ticks = merged
        .runtime_minutes
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes as i64 * 60 * 10_000_000);
    let locked = &existing_row.locked_fields;
    let is_locked = |field: &str| is_metadata_field_locked(locked, field);
    let extra_data = metadata_extra_data(&merged, is_locked("ProductionLocations"));
    let existing_overview_empty = existing_row
        .overview
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_tagline_empty = existing_row
        .tagline
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_official_rating_empty = existing_row
        .official_rating
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_original_title_empty = existing_row
        .original_title
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    let existing_json_array_empty =
        |value: &serde_json::Value| value.as_array().is_none_or(Vec::is_empty);

    let resolved_name = if is_locked("Name") {
        None
    } else if options.fill_missing_only {
        let should_replace_title = is_placeholder_episode_title(&existing_row.name)
            || (options.refresh_non_chinese_title
                && !emby_core::chinese::contains_hanzi(&existing_row.name)
                && merged
                    .title
                    .as_deref()
                    .is_some_and(emby_core::chinese::contains_hanzi));
        if should_replace_title {
            merged.title.clone()
        } else {
            None
        }
    } else {
        merged.title.clone()
    };

    let resolved_sort_name = if is_locked("SortName") {
        None
    } else if options.fill_missing_only {
        resolved_name.as_ref().map(|t| t.to_lowercase())
    } else {
        merged
            .sort_title
            .clone()
            .or_else(|| resolved_name.as_ref().map(|t| t.to_lowercase()))
    };

    let resolved_original_title = if is_locked("OriginalTitle")
        || (options.fill_missing_only && !existing_original_title_empty)
    {
        None
    } else {
        merged.original_title.clone()
    };

    let resolved_overview =
        if is_locked("Overview") || (options.fill_missing_only && !existing_overview_empty) {
            None
        } else {
            merged.overview.clone()
        };

    let resolved_tagline =
        if is_locked("Tagline") || (options.fill_missing_only && !existing_tagline_empty) {
            None
        } else {
            merged.tagline.clone()
        };

    let resolved_official_rating = if is_locked("OfficialRating")
        || (options.fill_missing_only && !existing_official_rating_empty)
    {
        None
    } else {
        merged.official_rating.clone()
    };

    let resolved_community_rating = if is_locked("CommunityRating")
        || (options.fill_missing_only && existing_row.community_rating.is_some())
    {
        None
    } else {
        merged.community_rating
    };

    let resolved_production_year =
        if options.fill_missing_only && existing_row.production_year.is_some() {
            None
        } else {
            merged.year
        };

    let resolved_premiere_date =
        if options.fill_missing_only && existing_row.premiere_date.is_some() {
            None
        } else {
            premiere_date
        };

    let resolved_end_date = if options.fill_missing_only && existing_row.end_date.is_some() {
        None
    } else {
        end_date
    };

    let resolved_run_time_ticks = if is_locked("Runtime") || existing_row.run_time_ticks.is_some() {
        None
    } else {
        run_time_ticks
    };

    let choose_array = |field: &str, existing: &serde_json::Value, incoming: serde_json::Value| {
        if is_locked(field) {
            return None;
        }
        let incoming_empty = incoming.as_array().is_none_or(Vec::is_empty);
        let existing_empty = existing_json_array_empty(existing);
        if options.fill_missing_only {
            return (existing_empty && !incoming_empty).then_some(incoming);
        }
        if !options.replace_metadata && !existing_empty && incoming_empty {
            return None;
        }
        Some(incoming)
    };

    let resolved_people = choose_array(
        "Cast",
        &existing_row.people,
        serde_json::Value::Array(people_arr.clone()),
    );
    let resolved_genres = choose_array("Genres", &existing_row.genres, genres_val);
    let resolved_studios = choose_array("Studios", &existing_row.studios, studios_val);
    let resolved_tags = choose_array("Tags", &existing_row.tags, tags_val);

    let update = MediaItemUpdate {
        name: resolved_name.clone(),
        original_title: resolved_original_title,
        sort_name: resolved_sort_name,
        overview: resolved_overview,
        tagline: resolved_tagline,
        production_year: resolved_production_year,
        community_rating: resolved_community_rating,
        official_rating: resolved_official_rating,
        premiere_date: resolved_premiere_date,
        end_date: resolved_end_date,
        run_time_ticks: resolved_run_time_ticks,
        index_number: match item_type {
            "Season" => {
                if options.fill_missing_only {
                    existing_row
                        .index_number
                        .is_none()
                        .then_some(merged.season_number)
                        .flatten()
                } else {
                    merged.season_number
                }
            }
            "Episode" => {
                if options.fill_missing_only {
                    existing_row
                        .index_number
                        .is_none()
                        .then_some(merged.episode_number)
                        .flatten()
                } else {
                    merged.episode_number
                }
            }
            _ => None,
        },
        parent_index_number: match item_type {
            "Episode" => {
                if options.fill_missing_only {
                    existing_row
                        .parent_index_number
                        .is_none()
                        .then_some(merged.season_number)
                        .flatten()
                } else {
                    merged.season_number
                }
            }
            _ => None,
        },
        provider_ids: Some(provider_ids_json),
        replace_provider_ids,
        people: resolved_people.clone(),
        genres: resolved_genres,
        studios: resolved_studios,
        tags: resolved_tags,
        external_urls: Some(external_urls),
        extra_data,
        tmdb_collection_id: merged
            .collection_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        tmdb_collection_name: merged
            .collection_name
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        ..Default::default()
    };

    let metadata_item_id = update_metadata(pool, item_id, &update).await?;
    let hierarchy_item_id = canonical_hierarchy_version_id(pool, metadata_item_id)
        .await?
        .unwrap_or(metadata_item_id);
    if resolved_people.is_some() {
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
    }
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
        if let Some(series_name) = resolved_name.as_deref() {
            propagate_series_name(pool, hierarchy_item_id, series_name).await?;
        }
    }
    if item_type == "Season" {
        if let Some(season_name) = resolved_name.as_deref() {
            propagate_season_name(pool, hierarchy_item_id, season_name).await?;
        }
    }
    info!("Scraped '{}' successfully", name);

    // ── Step 6: 写入 NFO（SaveLocalMetadata；FillMissing 追更模式不覆盖用户 NFO）──
    if options.save_local_metadata && !options.fill_missing_only {
        if let Some(mpath) = media_path {
            let nfo_path = nfo_path_for_media_item(mpath, item_type);
            let nfo_data = build_nfo_data(&merged, item_type, &people_arr);
            if let Err(error) = write_nfo(&nfo_path, &nfo_data).await {
                warn!(path = %nfo_path.display(), %error, "Failed to write local NFO (metadata already saved in DB)");
            } else {
                info!("Wrote NFO: {}", nfo_path.display());
            }
        }
    }

    // ── Step 7: 电影自动合集（ImportCollections + MinCollectionItems）──
    let touched_collection_id = merged
        .collection_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let touched_collection_name = merged
        .collection_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    if item_type == "Movie"
        && options.import_collections
        && !options.defer_collection_sync
        && let Some(collection_tmdb_id) = touched_collection_id.as_deref()
    {
        if let Err(error) = sync_movie_tmdb_collection(
            pool,
            metadata_item_id,
            collection_tmdb_id,
            touched_collection_name.as_deref(),
            options.min_collection_items,
            cache_dir,
            lang,
            image_lang,
            proxy_url,
        )
        .await
        {
            warn!(
                collection_tmdb_id,
                "Failed to sync automatic TMDB collection for '{}': {error}", name
            );
        }
    }

    Ok(ScrapeOutcome::Updated {
        tmdb_collection_id: touched_collection_id,
        tmdb_collection_name: touched_collection_name,
    })
}

fn is_metadata_field_locked(locked_fields: &serde_json::Value, field: &str) -> bool {
    locked_fields.as_array().is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|locked| locked.eq_ignore_ascii_case(field))
        })
    })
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
    let stripped = strip_provider_id_tags(raw);
    let trimmed = stripped.trim();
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

fn metadata_extra_data(
    meta: &MetadataResult,
    production_locations_locked: bool,
) -> Option<serde_json::Value> {
    let mut object = serde_json::Map::new();
    if let Some(status) = meta
        .status
        .as_deref()
        .map(normalize_series_status)
        .filter(|status| !status.is_empty())
    {
        object.insert("Status".into(), serde_json::Value::String(status));
    }
    if !production_locations_locked && !meta.production_locations.is_empty() {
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
    media_type: MediaType,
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
        let Some(image_type) = local_image_type(media_type, media_path, path) else {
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

fn local_image_type(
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
                tvdb_hierarchy_provider_key(pool, item_id, media_type).await?
            }
            MediaType::Person => None,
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
    item_id: Uuid,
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
        remote_image_score(b, language)
            .partial_cmp(&remote_image_score(a, language))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    matching
}

fn remote_image_score(image: &RemoteImageResult, language: &str) -> f64 {
    let mut score = image.rating.unwrap_or(0.0);
    let preferred = language.trim().to_ascii_lowercase();
    let preferred_base = preferred.split('-').next().unwrap_or(&preferred);
    if preferred == "none" {
        match image.language.as_deref().map(str::to_ascii_lowercase) {
            None => score += 1000.0,
            Some(lang) if lang == "en" => score += 50.0,
            _ => {}
        }
    } else {
        match image.language.as_deref().map(str::to_ascii_lowercase) {
            Some(lang) if lang == preferred => score += 1000.0,
            Some(lang) if lang == preferred_base => score += 900.0,
            None => score += 100.0,
            Some(lang) if lang == "en" => score += 50.0,
            _ => {}
        }
    }
    if let Some(width) = image.width {
        score += (width.min(3840) as f64) / 10_000.0;
    }
    score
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
        let path = entry.path();
        let is_strm = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
        if is_strm || emby_scanner::formats::is_video_file(&path) {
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
    use tokio::io::AsyncWriteExt;
    if overwrite {
        let file_name = dest
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("artwork");
        let temp_path = dest.with_file_name(format!(
            ".{file_name}.linlang-{}.tmp",
            Uuid::new_v4().simple()
        ));
        let write_result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await?;
            file.write_all(&bytes).await?;
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&temp_path, &dest).await
        }
        .await;
        if let Err(error) = write_result {
            let _ = tokio::fs::remove_file(&temp_path).await;
            warn!(
                dest = %dest.display(),
                %error,
                "Cannot overwrite local artwork copy alongside media file"
            );
        }
        return;
    }
    // Atomic no-clobber write avoids concurrent race conditions when sibling
    // files or parallel scrapes target the same artwork filename.
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)
        .await
    {
        Ok(mut file) => {
            if let Err(error) = file.write_all(&bytes).await {
                warn!(
                    dest = %dest.display(),
                    %error,
                    "Cannot write local artwork copy alongside media file"
                );
                let _ = tokio::fs::remove_file(&dest).await;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            warn!(
                dest = %dest.display(),
                %error,
                "Cannot save local artwork copy alongside media file"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_library_tmdb_collection(
    pool: &PgPool,
    library_id: Uuid,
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
            });
        let Some(tmdb_key) = tmdb_key else {
            return Ok(());
        };
        owned_tmdb =
            crate::tmdb::TmdbProvider::with_proxy(tmdb_key, 2, proxy_url).with_language(language);
        &owned_tmdb
    };
    if created || existing_overview_missing {
        match tmdb
            .get_collection_metadata(tmdb_collection_id, Some(language))
            .await
        {
            Ok(meta) => {
                let resolved_name = meta.title.as_deref().filter(|v| !v.trim().is_empty());
                let resolved_overview = meta.overview.as_deref().filter(|v| !v.trim().is_empty());
                let provider_ids = serde_json::json!({ "Tmdb": tmdb_collection_id });
                if let Err(error) = emby_db::repo::collections::update_manual_metadata(
                    pool,
                    collection_id,
                    resolved_name,
                    resolved_overview,
                    resolved_overview.is_some(),
                    Some(&provider_ids),
                    None,
                )
                .await
                {
                    warn!(collection_id = %collection_id, tmdb_collection_id, %error, "Failed to update automatic TMDB collection metadata");
                }
            }
            Err(error) => {
                warn!(collection_id = %collection_id, tmdb_collection_id, %error, "Failed to fetch TMDB collection metadata");
            }
        }
    }
    if !has_primary_image || !has_backdrop_image {
        match tmdb.get_collection_images(tmdb_collection_id).await {
            Ok(images) => match build_http_client(proxy_url) {
                Ok(client) => {
                    for (image_type, already_present) in [
                        ("Primary", has_primary_image),
                        ("Backdrop", has_backdrop_image),
                    ] {
                        if already_present {
                            continue;
                        }
                        if let Some(img) = best_remote_image(&images, image_type, image_language, 0)
                        {
                            match download_image(&client, &img.url, cache_dir).await {
                                Ok(stored) => {
                                    if let Err(error) = upsert_owned_image(
                                        pool,
                                        "Collection",
                                        collection_id,
                                        image_type,
                                        0,
                                        &stored.path,
                                        &stored.tag,
                                        img.width,
                                        img.height,
                                    )
                                    .await
                                    {
                                        warn!(collection_id = %collection_id, image_type, %error, "Failed to store TMDB collection image");
                                    }
                                }
                                Err(error) => {
                                    warn!(collection_id = %collection_id, image_type, %error, "Failed to download TMDB collection image");
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    warn!(collection_id = %collection_id, %error, "Failed to build HTTP client for TMDB collection images");
                }
            },
            Err(error) => {
                warn!(collection_id = %collection_id, tmdb_collection_id, %error, "Failed to fetch TMDB collection images");
            }
        }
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

#[allow(clippy::too_many_arguments)]
async fn sync_movie_tmdb_collection(
    pool: &PgPool,
    movie_version_id: Uuid,
    tmdb_collection_id: &str,
    fallback_name: Option<&str>,
    min_collection_items: usize,
    cache_dir: &Path,
    language: &str,
    image_language: &str,
    proxy_url: Option<&str>,
) -> anyhow::Result<()> {
    let library_id: Option<Uuid> = sqlx::query_scalar(
        r#"SELECT entity.library_id
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1"#,
    )
    .bind(movie_version_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    let Some(library_id) = library_id else {
        return Ok(());
    };
    sync_library_tmdb_collection(
        pool,
        library_id,
        tmdb_collection_id,
        fallback_name,
        min_collection_items,
        cache_dir,
        language,
        image_language,
        proxy_url,
        None,
    )
    .await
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

fn provider_ids_json_to_map(value: &serde_json::Value) -> HashMap<String, String> {
    value
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| (k.clone(), s.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn apply_local_images_if_any(
    pool: &PgPool,
    item_id: Uuid,
    media_type: MediaType,
    media_path: Option<&Path>,
    local_image_paths: &[PathBuf],
) -> anyhow::Result<()> {
    if local_image_paths.is_empty() {
        return Ok(());
    }
    let (mut image_tags_map, mut backdrop_tag_values) = existing_image_tags(pool, item_id).await?;
    apply_local_images(
        pool,
        item_id,
        media_type,
        media_path,
        local_image_paths,
        &mut image_tags_map,
        &mut backdrop_tag_values,
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn try_reuse_canonical_target(
    pool: &PgPool,
    item_id: Uuid,
    current_entity_id: Uuid,
    target_row: &MediaItemRow,
    incoming_provider_ids: &HashMap<String, String>,
    expected_episode_coords: Option<(Uuid, i32, i32)>,
    media_type: MediaType,
    media_path: Option<&Path>,
    local_image_paths: &[PathBuf],
    options: &ScrapeOptions,
    has_image_providers: bool,
    tvdb_available: bool,
    name: &str,
    reason: &str,
) -> anyhow::Result<Option<ScrapeOutcome>> {
    if target_row.entity_id == current_entity_id {
        return Ok(None);
    }
    if has_conflicting_provider_id(&target_row.provider_ids, incoming_provider_ids) {
        return Ok(None);
    }
    if !entity_metadata_is_complete(target_row, options, has_image_providers, tvdb_available) {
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
    apply_local_images_if_any(pool, bound_id, media_type, media_path, local_image_paths).await?;
    info!(
        item_id = %bound_id,
        target_entity_id = %target_row.entity_id,
        name = %name,
        reason = %reason,
        "Reused existing canonical entity (skipped redundant remote scrape)"
    );
    Ok(Some(ScrapeOutcome::ReusedExisting))
}

async fn propagate_series_name(
    pool: &PgPool,
    series_id: Uuid,
    series_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2c: lock target entities in ascending UUID order before updating so
    // name propagation never deadlocks against concurrent playstate/metadata writes.
    let locked_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM media_entities WHERE series_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(series_id)
    .fetch_all(&mut *tx)
    .await?;
    if locked_ids.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    let updated_rows: Vec<(
        Uuid,
        String,
        Option<String>,
        Option<String>,
        serde_json::Value,
    )> = sqlx::query_as(
        r#"UPDATE media_entities
               SET extra_data = jsonb_set(
                       CASE
                           WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                           THEN COALESCE(extra_data, '{}'::jsonb)
                           ELSE '{}'::jsonb
                       END,
                       '{SeriesName}',
                       to_jsonb($2::text),
                       true
                   ),
                   date_modified = NOW()
               WHERE id = ANY($1)
                 AND (
                       (CASE
                            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                            THEN COALESCE(extra_data, '{}'::jsonb)
                            ELSE '{}'::jsonb
                        END) ->> 'SeriesName'
                   ) IS DISTINCT FROM $2
               RETURNING id, name, original_title, sort_name, extra_data"#,
    )
    .bind(&locked_ids)
    .bind(series_name)
    .fetch_all(&mut *tx)
    .await?;
    refresh_entity_search_keys_tx(&mut tx, &updated_rows).await?;
    tx.commit().await?;
    Ok(())
}

async fn refresh_entity_search_keys_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rows: &[(
        Uuid,
        String,
        Option<String>,
        Option<String>,
        serde_json::Value,
    )],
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
           FROM UNNEST($1::uuid[], $2::text[], $3::text[])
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
    season_id: Uuid,
    season_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2a -> Tier 2c: lock season version first, then all affected entities
    // in ascending UUID order before updating.
    let season_entity_id: Option<Uuid> =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1 FOR SHARE")
            .bind(season_id)
            .fetch_optional(&mut *tx)
            .await?;
    let locked_ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT id
             FROM media_entities
            WHERE ($1::uuid IS NOT NULL AND id = $1)
               OR season_id = $2
            ORDER BY id
            FOR UPDATE"#,
    )
    .bind(season_entity_id)
    .bind(season_id)
    .fetch_all(&mut *tx)
    .await?;
    if locked_ids.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    let updated_rows: Vec<(Uuid, String, Option<String>, Option<String>, serde_json::Value)> =
        sqlx::query_as(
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
               WHERE entity.id = ANY($1)
                 AND (
                       (CASE
                            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                            THEN COALESCE(extra_data, '{}'::jsonb)
                            ELSE '{}'::jsonb
                        END) ->> 'SeasonName'
                   ) IS DISTINCT FROM $2
               RETURNING entity.id, entity.name, entity.original_title, entity.sort_name, entity.extra_data"#,
        )
        .bind(&locked_ids)
        .bind(season_name)
        .fetch_all(&mut *tx)
        .await?;
    refresh_entity_search_keys_tx(&mut tx, &updated_rows).await?;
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
        assert_eq!(ranked_zh[0].url, "https://example.test/zh.jpg");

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

fn stage_image(
    image_type: &str,
    image_index: i32,
    stored: &StoredImageBlob,
    remote: &RemoteImageResult,
) -> StagedImage {
    StagedImage {
        image_type: image_type.to_owned(),
        image_index,
        path: stored.path.to_string_lossy().into_owned(),
        tag: stored.tag.clone(),
        width: remote.width.and_then(|w| i32::try_from(w).ok()),
        height: remote.height.and_then(|h| i32::try_from(h).ok()),
        format: stored.format.clone(),
        size: Some(stored.size),
    }
}

/// 插入或更新 images 表（Entity 归属）
async fn upsert_image(
    pool: &PgPool,
    entity_id: Uuid,
    image_type: &str,
    image_index: i32,
    path: &Path,
    tag: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> emby_core::error::AppResult<()> {
    upsert_owned_image(
        pool,
        "Entity",
        entity_id,
        image_type,
        image_index,
        path,
        tag,
        width,
        height,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn upsert_owned_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    image_index: i32,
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
        (image_type != "Backdrop").then_some(image_index),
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

    fn sample_row(item_type: &str) -> MediaItemRow {
        MediaItemRow {
            id: Uuid::new_v4(),
            public_id: 100,
            entity_id: Uuid::new_v4(),
            presentation_id: Uuid::new_v4(),
            guid: None,
            etag: None,
            name: "Inception".into(),
            original_title: None,
            sort_name: None,
            r#type: item_type.into(),
            parent_id: None,
            parent_public_id: None,
            series_id: None,
            series_public_id: None,
            season_id: None,
            season_public_id: None,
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
            library_id: Uuid::new_v4(),
            library_public_id: Some(10),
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
}
