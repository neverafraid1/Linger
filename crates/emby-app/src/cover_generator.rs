//! Application service for library and collection cover generation.
//!
//! Coordinates configuration persistence, target enumeration, local-only poster
//! collection, blocking render execution, manual-cover protection, batch/scheduled
//! refreshes, and custom font storage.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::Utc;
use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::cover_generator::{
    COVER_GENERATOR_SETTING_KEY, CUSTOM_FONT_PREFIX, CoverAspectRatio, CoverColorMode,
    CoverFontScale, CoverGeneratorConfig, CoverImageFormat, CoverSelectionMode, CoverTargetConfig,
    CoverTargetKind, CoverTemplate, DEFAULT_COVER_ENGLISH_FONT, DEFAULT_COVER_FONT,
    ResolvedCoverTargetConfig, default_english_subtitle_for_kind, format_cover_target_key,
    normalize_hex_color, parse_cover_target_key, parse_custom_font_id,
    sanitize_custom_font_filename,
};
use emby_core::error::{AppError, AppResult};
use emby_core::state::AppState;
use emby_core::virtual_library::{
    VirtualHdrFilter, VirtualLibraryConfig, VirtualLibraryMode, VirtualResolutionFilter,
};
use emby_db::models::{CollectionRow, LibraryRow, MediaItemRow};
use emby_db::repo::VisibilityPolicy;
use emby_db::repo::items::{ItemQuery, VirtualLibraryQuery};
use emby_dto::admin::cover_generator::{
    CoverAspectRatioDto, CoverBatchGenerateResponse, CoverBatchItemResultDto,
    CoverBatchItemStatusDto, CoverColorModeDto, CoverFontInfoDto, CoverFontScaleDto,
    CoverGenerateRequest, CoverGenerateResponse, CoverGeneratorConfigResponse, CoverImageFormatDto,
    CoverPreviewRequest, CoverSelectionModeDto, CoverTargetConfigDto, CoverTargetConfigPatchDto,
    CoverTargetKindDto, CoverTargetSummaryDto, CoverTemplateDto, UpdateCoverGeneratorConfigRequest,
};
use emby_media::cover_generator::{
    CoverFontInfo, CoverPosterInput, CoverRenderError, CoverRenderInput, RenderedCover,
    evict_cached_font, list_available_fonts, render_cover, validate_font_bytes,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex as AsyncMutex, Semaphore, watch};
use tracing::{debug, warn};
use uuid::Uuid;

const MAX_POSTER_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CONCURRENT_COVER_RENDERS: usize = 2;
const TICKS_PER_MINUTE: i64 = 600_000_000;
const UHD_4K_MIN_WIDTH: i32 = 3800;
const HD_MIN_WIDTH: i32 = 1280;
const MIN_CANDIDATE_POOL: usize = 24;
const MAX_CANDIDATE_POOL: usize = 128;

static CONFIG_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
static BATCH_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
static TARGET_COVER_LOCKS: OnceLock<KeyedAsyncLocks<String>> = OnceLock::new();
static COVER_RENDER_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

fn config_lock() -> &'static AsyncMutex<()> {
    CONFIG_LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn batch_lock() -> &'static AsyncMutex<()> {
    BATCH_LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn target_cover_lock(canonical_target_key: &str) -> Arc<AsyncMutex<()>> {
    TARGET_COVER_LOCKS
        .get_or_init(KeyedAsyncLocks::default)
        .lock_for(canonical_target_key.to_owned())
}

fn cover_render_semaphore() -> &'static Semaphore {
    COVER_RENDER_SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_COVER_RENDERS))
}

#[derive(Debug, Clone)]
pub enum TargetSource {
    PhysicalLibrary(LibraryRow),
    VirtualLibrary {
        library: LibraryRow,
        config: Box<VirtualLibraryConfig>,
    },
    Collection(CollectionRow),
}

#[derive(Debug, Clone)]
pub struct TargetDescriptor {
    pub target_key: String,
    pub kind: CoverTargetKind,
    pub target_id: i64,
    pub name: String,
    pub collection_type: Option<String>,
    pub is_virtual: bool,
    pub source: TargetSource,
}

#[derive(Debug, Clone)]
pub struct CoverTargetSummary {
    pub target_key: String,
    pub kind: CoverTargetKind,
    pub id: i64,
    pub name: String,
    pub collection_type: Option<String>,
    pub is_virtual: bool,
    pub default_aspect_ratio: CoverAspectRatio,
    pub default_subtitle: String,
    pub has_primary_image: bool,
    pub is_generated_cover: bool,
    pub has_manual_cover: bool,
    pub current_image_tag: Option<String>,
    pub config: CoverTargetConfig,
}

#[derive(Debug, Clone)]
pub struct CoverOverrideParams {
    pub target_key: String,
    pub template: Option<CoverTemplate>,
    pub aspect_ratio: Option<CoverAspectRatio>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub font: Option<String>,
    pub english_font: Option<String>,
    pub font_scale: Option<CoverFontScale>,
    pub selection_mode: Option<CoverSelectionMode>,
    pub color_mode: Option<CoverColorMode>,
    pub bg_color: Option<String>,
    pub output_format: Option<CoverImageFormat>,
    pub pinned_item_ids: Option<Vec<i64>>,
    pub excluded_item_ids: Option<Vec<i64>>,
    pub random_seed: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GenerateCoverParams {
    pub overrides: CoverOverrideParams,
    pub save_config: bool,
}

#[derive(Debug, Clone)]
pub struct GeneratedCoverOutcome {
    pub target_key: String,
    pub image_tag: String,
    pub width: u32,
    pub height: u32,
    pub palette_hex: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchItemStatus {
    Generated,
    SkippedManual,
    SkippedExcluded,
    Failed,
}

#[derive(Debug, Clone)]
pub struct BatchItemOutcome {
    pub target_key: String,
    pub name: String,
    pub status: BatchItemStatus,
    pub image_tag: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BatchGenerateOutcome {
    pub generated: u32,
    pub skipped_manual: u32,
    pub skipped_excluded: u32,
    pub failed: u32,
    pub results: Vec<BatchItemOutcome>,
}

// ── Configuration Persistence ─────────────────────────────────────────────────

pub async fn load_config(state: &AppState) -> AppResult<CoverGeneratorConfig> {
    let raw = emby_db::repo::settings::get(&state.db, COVER_GENERATOR_SETTING_KEY).await?;
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(CoverGeneratorConfig::default());
    };
    match serde_json::from_str::<CoverGeneratorConfig>(&raw) {
        Ok(cfg) => Ok(cfg.normalized()),
        Err(error) => {
            warn!(
                %error,
                "Malformed cover generator configuration in server_settings; falling back to defaults"
            );
            Ok(CoverGeneratorConfig::default())
        }
    }
}

async fn save_config(state: &AppState, cfg: &CoverGeneratorConfig) -> AppResult<()> {
    let normalized = cfg.clone().normalized();
    let serialized = serde_json::to_string(&normalized).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize cover generator config: {error}"
        ))
    })?;
    emby_db::repo::settings::set(&state.db, COVER_GENERATOR_SETTING_KEY, &serialized).await
}

pub async fn update_config(
    state: &AppState,
    req: UpdateCoverGeneratorConfigRequest,
) -> AppResult<CoverGeneratorConfig> {
    let _guard = config_lock().lock().await;
    let mut cfg = load_config(state).await?;
    apply_global_config_patch(&mut cfg, &req)?;

    let mut explicitly_patched_excluded: HashMap<String, bool> = HashMap::new();
    if let Some(excluded_keys) = req.excluded_target_keys {
        let canonical_keys = parse_and_dedupe_target_keys(&excluded_keys)?;
        let excluded_set: HashSet<&str> = canonical_keys.iter().map(String::as_str).collect();
        for (key, target) in &mut cfg.targets {
            target.excluded = excluded_set.contains(key.as_str());
        }
        cfg.excluded_target_keys = canonical_keys;
    }

    if let Some(targets) = req.targets {
        for (raw_key, patch) in targets {
            let (kind, id) = parse_target_key_checked(&raw_key)?;
            let canonical_key = format_cover_target_key(kind, id);
            let entry = cfg.targets.entry(canonical_key.clone()).or_default();
            let patched_excluded = apply_target_config_patch(entry, patch)?;
            if let Some(excluded) = patched_excluded {
                explicitly_patched_excluded.insert(canonical_key, excluded);
            }
        }
    }

    for (key, excluded) in explicitly_patched_excluded {
        sync_excluded_target_key(&mut cfg.excluded_target_keys, &key, excluded);
    }

    let normalized = cfg.normalized();
    save_config(state, &normalized).await?;
    Ok(normalized)
}

fn apply_global_config_patch(
    cfg: &mut CoverGeneratorConfig,
    req: &UpdateCoverGeneratorConfigRequest,
) -> AppResult<()> {
    if let Some(template) = req.default_template {
        cfg.default_template = template_from_dto(template);
    }
    if let Some(ref font) = req.default_font {
        cfg.default_font = validate_font_id(font, "DefaultFont")?;
    }
    if let Some(ref english_font) = req.default_english_font {
        cfg.default_english_font = validate_font_id(english_font, "DefaultEnglishFont")?;
    }
    if let Some(font_scale) = req.default_font_scale {
        cfg.default_font_scale = font_scale_from_dto(font_scale);
    }
    if let Some(selection_mode) = req.default_selection_mode {
        cfg.default_selection_mode = selection_mode_from_dto(selection_mode);
    }
    if let Some(color_mode) = req.default_color_mode {
        cfg.default_color_mode = color_mode_from_dto(color_mode);
    }
    if let Some(ref bg_color) = req.default_bg_color {
        cfg.default_bg_color = validate_hex_color(bg_color, "DefaultBgColor")?;
    }
    if let Some(output_format) = req.default_output_format {
        cfg.default_output_format = image_format_from_dto(output_format);
    }
    if let Some(respect_manual_covers) = req.respect_manual_covers {
        cfg.respect_manual_covers = respect_manual_covers;
    }
    Ok(())
}

fn apply_target_config_patch(
    entry: &mut CoverTargetConfig,
    patch: CoverTargetConfigPatchDto,
) -> AppResult<Option<bool>> {
    apply_target_style_patch(entry, &patch)?;
    apply_target_typography_patch(entry, &patch)?;
    apply_target_item_overrides_patch(entry, &patch)?;
    if let Some(excluded) = patch.excluded {
        entry.excluded = excluded;
        return Ok(Some(excluded));
    }
    Ok(None)
}

fn apply_target_style_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(template) = patch.template {
        entry.template = template.map(template_from_dto);
    }
    if let Some(aspect_ratio) = patch.aspect_ratio {
        entry.aspect_ratio = aspect_ratio.map(aspect_ratio_from_dto);
    }
    if let Some(selection_mode) = patch.selection_mode {
        entry.selection_mode = selection_mode.map(selection_mode_from_dto);
    }
    if let Some(color_mode) = patch.color_mode {
        entry.color_mode = color_mode.map(color_mode_from_dto);
    }
    if let Some(ref bg_color) = patch.bg_color {
        entry.bg_color = match bg_color {
            Some(raw) if !raw.trim().is_empty() => Some(validate_hex_color(raw, "BgColor")?),
            _ => None,
        };
    }
    Ok(())
}

fn apply_target_typography_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(ref title) = patch.title {
        entry.title = title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    if let Some(ref subtitle) = patch.subtitle {
        entry.subtitle = subtitle
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    if let Some(ref font) = patch.font {
        entry.font = match font {
            Some(raw) if !raw.trim().is_empty() => Some(validate_font_id(raw, "Font")?),
            _ => None,
        };
    }
    if let Some(ref english_font) = patch.english_font {
        entry.english_font = match english_font {
            Some(raw) if !raw.trim().is_empty() => Some(validate_font_id(raw, "EnglishFont")?),
            _ => None,
        };
    }
    if let Some(font_scale) = patch.font_scale {
        entry.font_scale = font_scale.map(font_scale_from_dto);
    }
    Ok(())
}

fn apply_target_item_overrides_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(ref pinned) = patch.pinned_item_ids {
        entry.pinned_item_ids = parse_positive_item_ids(pinned, "PinnedItemIds")?;
    }
    if let Some(ref excluded_items) = patch.excluded_item_ids {
        entry.excluded_item_ids = parse_positive_item_ids(excluded_items, "ExcludedItemIds")?;
    }
    Ok(())
}

fn sync_excluded_target_key(keys: &mut Vec<String>, target_key: &str, excluded: bool) {
    keys.retain(|existing| existing != target_key);
    if excluded {
        keys.push(target_key.to_string());
    }
}

// ── Target Enumeration & Resolution ───────────────────────────────────────────

pub async fn list_targets(
    state: &AppState,
    cfg: &CoverGeneratorConfig,
) -> AppResult<Vec<CoverTargetSummary>> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let collections = emby_db::repo::collections::get_all(&state.db).await?;

    let library_ids: Vec<i64> = libraries.iter().map(|lib| lib.id).collect();
    let collection_ids: Vec<i64> = collections.iter().map(|col| col.id).collect();

    let library_tags: HashMap<i64, String> =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Library", &library_ids, false)
            .await?
            .into_iter()
            .collect();
    let collection_tags: HashMap<i64, String> = emby_db::repo::images::list_owner_primary_tags(
        &state.db,
        "Collection",
        &collection_ids,
        false,
    )
    .await?
    .into_iter()
    .collect();

    let mut summaries = Vec::with_capacity(libraries.len() + collections.len());
    for lib in libraries {
        let current_tag = library_tags.get(&lib.id).cloned();
        let is_virtual = lib.is_virtual();
        summaries.push(build_target_summary(
            cfg,
            CoverTargetKind::Library,
            lib.id,
            lib.name,
            Some(lib.r#type),
            is_virtual,
            current_tag,
        ));
    }
    for col in collections {
        let current_tag = collection_tags.get(&col.id).cloned();
        summaries.push(build_target_summary(
            cfg,
            CoverTargetKind::Collection,
            col.id,
            col.name,
            None,
            false,
            current_tag,
        ));
    }
    Ok(summaries)
}

fn build_target_summary(
    cfg: &CoverGeneratorConfig,
    kind: CoverTargetKind,
    id: i64,
    name: String,
    collection_type: Option<String>,
    is_virtual: bool,
    current_image_tag: Option<String>,
) -> CoverTargetSummary {
    let target_key = format_cover_target_key(kind, id);
    let mut target_cfg = cfg.targets.get(&target_key).cloned().unwrap_or_default();
    if cfg
        .excluded_target_keys
        .iter()
        .any(|key| key == &target_key)
    {
        target_cfg.excluded = true;
    }

    let has_primary_image = current_image_tag.is_some();
    let is_generated_cover = current_image_tag.is_some()
        && current_image_tag.as_deref() == target_cfg.last_generated_tag.as_deref();
    let has_manual_cover = has_primary_image && !is_generated_cover;
    let default_subtitle = default_english_subtitle_for_kind(&name, kind);

    CoverTargetSummary {
        target_key,
        kind,
        id,
        name,
        collection_type,
        is_virtual,
        default_aspect_ratio: kind.default_aspect_ratio(),
        default_subtitle,
        has_primary_image,
        is_generated_cover,
        has_manual_cover,
        current_image_tag,
        config: target_cfg,
    }
}

pub async fn resolve_target_descriptor(
    state: &AppState,
    raw_target_key: &str,
) -> AppResult<TargetDescriptor> {
    let (kind, id) = parse_target_key_checked(raw_target_key)?;
    let target_key = format_cover_target_key(kind, id);
    match kind {
        CoverTargetKind::Library => {
            let library = emby_db::repo::libraries::get_by_id(&state.db, id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Library target '{target_key}' not found"))
                })?;
            let name = library.name.clone();
            let collection_type = Some(library.r#type.clone());
            let (is_virtual, source) = match library.virtual_library_config() {
                Some(config) => (
                    true,
                    TargetSource::VirtualLibrary {
                        library,
                        config: Box::new(config),
                    },
                ),
                None => (false, TargetSource::PhysicalLibrary(library)),
            };
            Ok(TargetDescriptor {
                target_key,
                kind,
                target_id: id,
                name,
                collection_type,
                is_virtual,
                source,
            })
        }
        CoverTargetKind::Collection => {
            let collection = emby_db::repo::collections::get_by_id(&state.db, id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Collection target '{target_key}' not found"))
                })?;
            let name = collection.name.clone();
            Ok(TargetDescriptor {
                target_key,
                kind,
                target_id: id,
                name,
                collection_type: None,
                is_virtual: false,
                source: TargetSource::Collection(collection),
            })
        }
    }
}

// ── Local-Only Poster Collection ──────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn collect_target_posters(
    state: &AppState,
    target: &TargetDescriptor,
    mode: CoverSelectionMode,
    pinned: &[i64],
    excluded: &[i64],
    prefer_backdrop: bool,
    seed: u64,
    limit: usize,
) -> AppResult<Vec<CoverPosterInput>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let candidate_limit = (limit.saturating_mul(5)).clamp(MIN_CANDIDATE_POOL, MAX_CANDIDATE_POOL);
    let pinned_entities = resolve_pinned_entities(state, pinned).await?;
    let excluded_set: HashSet<i64> = excluded.iter().copied().filter(|&id| id > 0).collect();

    let mut source_candidates = match &target.source {
        TargetSource::PhysicalLibrary(library) => {
            collect_physical_library_candidates(
                state,
                library,
                mode,
                &excluded_set,
                candidate_limit,
            )
            .await?
        }
        TargetSource::VirtualLibrary { library, config } => {
            collect_virtual_library_candidates(
                state,
                library,
                config,
                mode,
                &excluded_set,
                candidate_limit,
            )
            .await?
        }
        TargetSource::Collection(collection) => {
            collect_collection_candidates(state, collection, mode, &excluded_set).await?
        }
    };

    if mode == CoverSelectionMode::Random && source_candidates.len() > 1 {
        let mix_seed = seed ^ (target.target_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        deterministic_shuffle(&mut source_candidates, mix_seed);
    }

    let mut ordered_entity_ids =
        Vec::with_capacity(pinned_entities.len() + source_candidates.len());
    let mut seen_entities = HashSet::new();
    for entity_id in pinned_entities {
        if seen_entities.insert(entity_id) {
            ordered_entity_ids.push(entity_id);
        }
    }
    for entity_id in source_candidates {
        if seen_entities.insert(entity_id) {
            ordered_entity_ids.push(entity_id);
        }
    }

    read_local_entity_posters(state, &ordered_entity_ids, prefer_backdrop, limit).await
}

async fn resolve_pinned_entities(state: &AppState, pinned: &[i64]) -> AppResult<Vec<i64>> {
    let clean_ids: Vec<i64> = pinned.iter().copied().filter(|&id| id > 0).collect();
    if clean_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = emby_db::repo::items::get_by_ids(&state.db, &clean_ids).await?;
    let by_version: HashMap<i64, i64> = rows
        .into_iter()
        .map(|row| (row.id, row.entity_id))
        .collect();
    let mut entities = Vec::with_capacity(clean_ids.len());
    for version_id in clean_ids {
        if let Some(&entity_id) = by_version.get(&version_id) {
            entities.push(entity_id);
        }
    }
    Ok(entities)
}

async fn collect_physical_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    let (sort_by, sort_order) = sql_sort_for_selection_mode(mode);
    let excluded_vec: Vec<i64> = excluded_set.iter().copied().collect();
    let base_query = ItemQuery {
        library_id: Some(library.id),
        item_types: Some(vec!["Movie".into(), "Series".into()]),
        exclude_ids: (!excluded_vec.is_empty()).then(|| excluded_vec.clone()),
        collapse_media_versions: true,
        sort_by: Some(sort_by.to_string()),
        sort_order: Some(sort_order.to_string()),
        start_index: 0,
        limit: Some(candidate_limit as i64),
        skip_total_count: true,
        ..ItemQuery::default()
    };

    let primary_rows = emby_db::repo::items::query_items(&state.db, &base_query)
        .await?
        .items;
    if !primary_rows.is_empty() {
        return Ok(prioritize_artwork_entity_ids(primary_rows));
    }

    // Fallback for non-Movie/Series physical libraries (e.g. home videos / music videos).
    let fallback_query = ItemQuery {
        item_types: Some(vec!["Video".into(), "MusicVideo".into()]),
        ..base_query
    };
    let fallback_rows = emby_db::repo::items::query_items(&state.db, &fallback_query)
        .await?
        .items;
    Ok(prioritize_artwork_entity_ids(fallback_rows))
}

async fn collect_virtual_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    config: &VirtualLibraryConfig,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    if config.mode == VirtualLibraryMode::ExternalList {
        return collect_external_list_library_candidates(
            state,
            library,
            config,
            mode,
            excluded_set,
            candidate_limit,
        )
        .await;
    }

    let source_ids = resolve_physical_source_library_ids(state, &config.source_library_ids).await?;
    if source_ids.is_empty() {
        return Ok(Vec::new());
    }

    let (sort_by, sort_order) = sql_sort_for_selection_mode(mode);
    let excluded_vec: Vec<i64> = excluded_set.iter().copied().collect();
    let allowed_types = virtual_allowed_item_types(&library.r#type);
    let (item_type, item_types) = if allowed_types.len() == 1 {
        (allowed_types.into_iter().next(), None)
    } else {
        (None, Some(allowed_types))
    };

    let now = Utc::now();
    let virtual_rule = VirtualLibraryQuery {
        rule_min_community_rating: config.min_community_rating,
        rule_max_community_rating: config.max_community_rating,
        min_production_year: config.min_year,
        max_production_year: config.max_year,
        min_runtime_ticks: config
            .min_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        max_runtime_ticks: config
            .max_runtime_minutes
            .map(|m| i64::from(m).saturating_mul(TICKS_PER_MINUTE)),
        required_genres_any: (!config.genres.is_empty()).then(|| config.genres.clone()),
        exclude_genres: (!config.exclude_genres.is_empty()).then(|| config.exclude_genres.clone()),
        required_studios_any: (!config.studios.is_empty()).then(|| config.studios.clone()),
        people: config.people.clone(),
        required_tags_all: (!config.tags.is_empty()).then(|| config.tags.clone()),
        exclude_tags: (!config.exclude_tags.is_empty()).then(|| config.exclude_tags.clone()),
        production_locations: (!config.production_locations.is_empty())
            .then(|| config.production_locations.clone()),
        added_after: config
            .added_within_days
            .map(|days| now - chrono::Duration::days(i64::from(days))),
        min_video_width: match config.resolution {
            VirtualResolutionFilter::Uhd4k => Some(UHD_4K_MIN_WIDTH),
            VirtualResolutionFilter::Hd => Some(HD_MIN_WIDTH),
            VirtualResolutionFilter::Any => None,
        },
        hdr_mode: match config.hdr_mode {
            VirtualHdrFilter::Any => None,
            VirtualHdrFilter::Hdr => Some("hdr".into()),
            VirtualHdrFilter::DolbyVision => Some("dolby_vision".into()),
            VirtualHdrFilter::Hdr10 => Some("hdr10".into()),
        },
        rule_is_played: None,
        rule_is_favorite: None,
        pinned_item_ids: config.pinned_item_ids.clone(),
        deterministic_random_seed: None,
        max_pool_items: config.max_items,
        taste_profile: None,
        has_explicit_client_sort: true,
    };

    let query = ItemQuery {
        library_ids: Some(source_ids),
        item_type,
        item_types,
        exclude_ids: (!excluded_vec.is_empty()).then_some(excluded_vec),
        collapse_media_versions: true,
        sort_by: Some(sort_by.to_string()),
        sort_order: Some(sort_order.to_string()),
        start_index: 0,
        limit: Some(candidate_limit as i64),
        skip_total_count: true,
        virtual_rule: Some(virtual_rule),
        ..ItemQuery::default()
    };

    let rows = emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items;
    Ok(prioritize_artwork_entity_ids(rows))
}

async fn collect_external_list_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    config: &VirtualLibraryConfig,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    let list = match config.external_list_id {
        Some(list_id) => emby_db::repo::external_lists::get_by_id(&state.db, list_id).await?,
        None => {
            emby_db::repo::external_lists::get_by_target_library_id(&state.db, library.id).await?
        }
    };
    let Some(list) = list else {
        return Ok(Vec::new());
    };

    let source_ids = resolve_physical_source_library_ids(state, &list.source_library_ids).await?;
    if source_ids.is_empty() {
        return Ok(Vec::new());
    }

    let policy = VisibilityPolicy::default();
    let pinned_targets = emby_db::repo::external_lists::filter_visible_pinned_targets(
        &state.db,
        &list.pinned_item_ids,
        &source_ids,
        &list.collection_type,
        policy,
    )
    .await?;
    let stubs = emby_db::repo::external_lists::list_item_stubs(&state.db, list.id).await?;
    let matched_map = emby_db::repo::external_lists::match_items_to_local_targets(
        &state.db,
        list.id,
        &source_ids,
        policy,
    )
    .await?;

    let max_items = list.max_items.filter(|&m| m > 0).map(|m| m as usize);
    let effective_limit = max_items.map_or(candidate_limit, |cap| cap.min(candidate_limit));
    let mut ordered_versions = Vec::new();
    let mut seen_versions = HashSet::new();
    for target in pinned_targets {
        if !excluded_set.contains(&target.version_id) && seen_versions.insert(target.version_id) {
            ordered_versions.push(target.version_id);
            if ordered_versions.len() >= effective_limit {
                break;
            }
        }
    }
    if ordered_versions.len() < effective_limit {
        for stub in stubs {
            if !external_list_collection_type_allows(&list.collection_type, &stub.media_type) {
                continue;
            }
            if let Some(local) = matched_map.get(&stub.id)
                && !excluded_set.contains(&local.version_id)
                && seen_versions.insert(local.version_id)
            {
                ordered_versions.push(local.version_id);
                if ordered_versions.len() >= effective_limit {
                    break;
                }
            }
        }
    }

    order_hydrated_versions(state, &ordered_versions, mode).await
}

fn external_list_collection_type_allows(collection_type: &str, media_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => media_type.eq_ignore_ascii_case("movie"),
        "tvshows" => {
            media_type.eq_ignore_ascii_case("tv") || media_type.eq_ignore_ascii_case("series")
        }
        _ => true,
    }
}

async fn collect_collection_candidates(
    state: &AppState,
    collection: &CollectionRow,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
) -> AppResult<Vec<i64>> {
    let member_ids: Vec<i64> = emby_db::repo::collections::get_item_ids(&state.db, collection.id)
        .await?
        .into_iter()
        .filter(|id| !excluded_set.contains(id))
        .collect();
    order_hydrated_versions(state, &member_ids, mode).await
}

async fn order_hydrated_versions(
    state: &AppState,
    ordered_version_ids: &[i64],
    mode: CoverSelectionMode,
) -> AppResult<Vec<i64>> {
    if ordered_version_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = emby_db::repo::items::get_by_ids(&state.db, ordered_version_ids).await?;
    let mut by_id: HashMap<i64, MediaItemRow> = rows.into_iter().map(|row| (row.id, row)).collect();
    let mut ranked: Vec<(usize, MediaItemRow)> = ordered_version_ids
        .iter()
        .enumerate()
        .filter_map(|(pos, id)| by_id.remove(id).map(|row| (pos, row)))
        .collect();

    match mode {
        CoverSelectionMode::TopRated => {
            ranked.sort_by(|(pos_a, a), (pos_b, b)| {
                let rating_a = a.community_rating.unwrap_or(-1.0);
                let rating_b = b.community_rating.unwrap_or(-1.0);
                rating_b.total_cmp(&rating_a).then_with(|| pos_a.cmp(pos_b))
            });
        }
        CoverSelectionMode::RecentlyAdded => {
            ranked.sort_by(|(pos_a, a), (pos_b, b)| {
                b.date_created
                    .cmp(&a.date_created)
                    .then_with(|| pos_a.cmp(pos_b))
            });
        }
        CoverSelectionMode::Random => {}
    }

    let ordered_rows = ranked.into_iter().map(|(_, row)| row).collect();
    Ok(prioritize_artwork_entity_ids(ordered_rows))
}

fn prioritize_artwork_entity_ids(rows: Vec<MediaItemRow>) -> Vec<i64> {
    let mut with_art = Vec::with_capacity(rows.len());
    let mut without_art = Vec::new();
    for row in rows {
        if row_has_artwork_tag(&row) {
            with_art.push(row.entity_id);
        } else {
            without_art.push(row.entity_id);
        }
    }
    with_art.extend(without_art);
    with_art
}

fn row_has_artwork_tag(row: &MediaItemRow) -> bool {
    let has_primary = row
        .image_tags
        .get("Primary")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|tag| !tag.is_empty());
    let has_backdrop = row
        .backdrop_image_tags
        .as_array()
        .is_some_and(|tags| !tags.is_empty());
    has_primary || has_backdrop
}

async fn resolve_physical_source_library_ids(
    state: &AppState,
    requested_source_ids: &[i64],
) -> AppResult<Vec<i64>> {
    let all_libs = emby_db::repo::libraries::get_all(&state.db).await?;
    let physical_ids: HashSet<i64> = all_libs
        .into_iter()
        .filter(|lib| !lib.is_virtual())
        .map(|lib| lib.id)
        .collect();
    let mut effective: Vec<i64> = if requested_source_ids.is_empty() {
        physical_ids.into_iter().collect()
    } else {
        requested_source_ids
            .iter()
            .copied()
            .filter(|id| physical_ids.contains(id))
            .collect()
    };
    effective.sort_unstable();
    effective.dedup();
    Ok(effective)
}

fn virtual_allowed_item_types(collection_type: &str) -> Vec<String> {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => vec!["Movie".into()],
        "tvshows" => vec!["Series".into()],
        _ => vec!["Movie".into(), "Series".into()],
    }
}

fn sql_sort_for_selection_mode(mode: CoverSelectionMode) -> (&'static str, &'static str) {
    match mode {
        CoverSelectionMode::TopRated => ("CommunityRating,DateCreated", "Descending,Descending"),
        CoverSelectionMode::RecentlyAdded => ("DateCreated", "Descending"),
        CoverSelectionMode::Random => ("CommunityRating,DateCreated", "Descending,Descending"),
    }
}

async fn read_local_entity_posters(
    state: &AppState,
    entity_ids: &[i64],
    prefer_backdrop: bool,
    limit: usize,
) -> AppResult<Vec<CoverPosterInput>> {
    const BACKDROP_FIRST: [(&str, bool); 2] = [("Backdrop", true), ("Primary", false)];
    const PRIMARY_FIRST: [(&str, bool); 2] = [("Primary", false), ("Backdrop", true)];

    let mut posters = Vec::with_capacity(limit);
    let mut has_backdrop = false;
    for &entity_id in entity_ids {
        if posters.len() >= limit {
            break;
        }
        // Once we have one widescreen backdrop for HeroBackdrop, prefer 2:3 Primary
        // posters for subsequent entities so floating hero cards get true portrait art.
        let image_types = if prefer_backdrop && !has_backdrop {
            &BACKDROP_FIRST
        } else {
            &PRIMARY_FIRST
        };
        if let Some(poster) = load_first_local_entity_image(state, entity_id, image_types).await? {
            has_backdrop |= poster.is_backdrop;
            posters.push(poster);
        }
    }
    Ok(posters)
}

async fn load_first_local_entity_image(
    state: &AppState,
    entity_id: i64,
    image_types: &[(&str, bool)],
) -> AppResult<Option<CoverPosterInput>> {
    for &(image_type, is_backdrop) in image_types {
        let Some((path, _tag)) = emby_db::repo::images::get_owner_image_path_and_tag(
            &state.db, "Entity", entity_id, image_type, 0,
        )
        .await?
        else {
            continue;
        };
        if let Some(bytes) = read_bounded_local_image(&path).await {
            return Ok(Some(CoverPosterInput { bytes, is_backdrop }));
        }
    }
    Ok(None)
}

async fn read_bounded_local_image(raw_path: &str) -> Option<Vec<u8>> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return None;
    }
    let path = Path::new(trimmed);
    let metadata = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        Err(error) => {
            debug!(path = trimmed, %error, "Skipping unavailable cover source image");
            return None;
        }
    };
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_POSTER_FILE_BYTES as u64 {
        return None;
    }

    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => {
            debug!(path = trimmed, %error, "Cannot open cover source image");
            return None;
        }
    };
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut limited = file.take(MAX_POSTER_FILE_BYTES as u64 + 1);
    if let Err(error) = limited.read_to_end(&mut bytes).await {
        debug!(path = trimmed, %error, "Cannot read cover source image");
        return None;
    }
    if bytes.is_empty() || bytes.len() > MAX_POSTER_FILE_BYTES {
        return None;
    }
    Some(bytes)
}

fn deterministic_shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = if seed == 0 {
        0x243F_6A88_85A3_08D3
    } else {
        seed
    };
    for i in (1..items.len()).rev() {
        state = splitmix64_next(state);
        let j = (state as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn splitmix64_next(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

// ── Rendering, Single Generation & Batch / Scheduled Generation ───────────────

pub async fn preview_target_cover(
    state: &AppState,
    params: CoverOverrideParams,
) -> AppResult<RenderedCover> {
    let descriptor = resolve_target_descriptor(state, &params.target_key).await?;
    let cfg = load_config(state).await?;
    render_for_descriptor(state, &descriptor, &cfg, Some(&params)).await
}

async fn render_for_descriptor(
    state: &AppState,
    descriptor: &TargetDescriptor,
    cfg: &CoverGeneratorConfig,
    overrides: Option<&CoverOverrideParams>,
) -> AppResult<RenderedCover> {
    let mut resolved = cfg.resolve_target(descriptor.kind, descriptor.target_id, &descriptor.name);
    let seed = if let Some(ov) = overrides {
        apply_runtime_overrides(&mut resolved, descriptor, ov)?;
        ov.random_seed.unwrap_or(0)
    } else {
        0
    };

    let prefer_backdrop =
        resolved.template == CoverTemplate::HeroBackdrop && !resolved.aspect_ratio.is_portrait();
    let poster_limit = poster_limit_for_template(resolved.template);
    let posters = collect_target_posters(
        state,
        descriptor,
        resolved.selection_mode,
        &resolved.pinned_item_ids,
        &resolved.excluded_item_ids,
        prefer_backdrop,
        seed,
        poster_limit,
    )
    .await?;

    let render_input = CoverRenderInput {
        template: resolved.template,
        aspect_ratio: resolved.aspect_ratio,
        title: resolved.title,
        subtitle: resolved.subtitle,
        font: resolved.font,
        english_font: resolved.english_font,
        font_scale: resolved.font_scale,
        color_mode: resolved.color_mode,
        bg_color: resolved.bg_color,
        output_format: resolved.output_format,
        posters,
        data_dir: state.config.data_dir.clone(),
    };

    let _permit = cover_render_semaphore()
        .acquire()
        .await
        .map_err(|_| AppError::InternalError("Cover render semaphore closed".into()))?;
    tokio::task::spawn_blocking(move || render_cover(&render_input))
        .await
        .map_err(|error| AppError::InternalError(format!("Cover render task failed: {error}")))?
        .map_err(|error| match error {
            CoverRenderError::InvalidInput(msg) => AppError::ValidationError(msg),
            other => AppError::InternalError(format!("Cover render failed: {other}")),
        })
}

fn apply_runtime_overrides(
    resolved: &mut ResolvedCoverTargetConfig,
    descriptor: &TargetDescriptor,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    apply_runtime_style_overrides(resolved, ov)?;
    apply_runtime_typography_overrides(resolved, descriptor, ov)?;
    if let Some(ref pinned) = ov.pinned_item_ids {
        resolved.pinned_item_ids = pinned.iter().copied().filter(|&id| id > 0).collect();
    }
    if let Some(ref excluded) = ov.excluded_item_ids {
        resolved.excluded_item_ids = excluded.iter().copied().filter(|&id| id > 0).collect();
    }
    Ok(())
}

fn apply_runtime_style_overrides(
    resolved: &mut ResolvedCoverTargetConfig,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    if let Some(template) = ov.template {
        resolved.template = template;
    }
    if let Some(aspect_ratio) = ov.aspect_ratio {
        resolved.aspect_ratio = aspect_ratio;
    }
    if let Some(selection_mode) = ov.selection_mode {
        resolved.selection_mode = selection_mode;
    }
    if let Some(color_mode) = ov.color_mode {
        resolved.color_mode = color_mode;
    }
    if let Some(ref bg_color) = ov.bg_color {
        resolved.bg_color = validate_hex_color(bg_color, "BgColor")?;
    }
    if let Some(output_format) = ov.output_format {
        resolved.output_format = output_format;
    }
    Ok(())
}

fn apply_runtime_typography_overrides(
    resolved: &mut ResolvedCoverTargetConfig,
    descriptor: &TargetDescriptor,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    if let Some(ref title) = ov.title {
        let trimmed = title.trim();
        resolved.title = if trimmed.is_empty() {
            descriptor.name.trim().to_string()
        } else {
            trimmed.to_string()
        };
    }
    if let Some(ref subtitle) = ov.subtitle {
        let trimmed = subtitle.trim();
        resolved.subtitle = if trimmed.is_empty() {
            default_english_subtitle_for_kind(&descriptor.name, descriptor.kind)
        } else {
            trimmed.to_string()
        };
    }
    if let Some(ref font) = ov.font {
        resolved.font = validate_font_id(font, "Font")?;
    }
    if let Some(ref english_font) = ov.english_font {
        resolved.english_font = validate_font_id(english_font, "EnglishFont")?;
    }
    if let Some(font_scale) = ov.font_scale {
        resolved.font_scale = font_scale;
    }
    Ok(())
}

fn poster_limit_for_template(template: CoverTemplate) -> usize {
    match template {
        CoverTemplate::DiagonalCollage | CoverTemplate::GridCollage => 9,
        CoverTemplate::LayeredFan => 5,
        CoverTemplate::HeroBackdrop => 4,
    }
}

pub async fn generate_and_apply_cover(
    state: &AppState,
    params: GenerateCoverParams,
) -> AppResult<GeneratedCoverOutcome> {
    let (kind, id) = parse_target_key_checked(&params.overrides.target_key)?;
    let canonical_key = format_cover_target_key(kind, id);
    let target_lock = target_cover_lock(&canonical_key);
    let _target_guard = target_lock.lock().await;

    let descriptor = resolve_target_descriptor(state, &canonical_key).await?;
    let cfg = load_config(state).await?;
    let rendered = render_for_descriptor(state, &descriptor, &cfg, Some(&params.overrides)).await?;

    apply_rendered_cover(
        state,
        &descriptor,
        rendered,
        params.save_config.then_some(&params.overrides),
    )
    .await
}

async fn apply_rendered_cover(
    state: &AppState,
    descriptor: &TargetDescriptor,
    rendered: RenderedCover,
    save_overrides: Option<&CoverOverrideParams>,
) -> AppResult<GeneratedCoverOutcome> {
    let image_tag = emby_metadata::images::image_content_tag(&rendered.bytes);
    let owner_type = match descriptor.kind {
        CoverTargetKind::Library => "Library",
        CoverTargetKind::Collection => "Collection",
    };

    crate::image_store::save_imported_image_bytes(
        state,
        owner_type,
        descriptor.target_id,
        "Primary",
        Some(0),
        &rendered.bytes,
        Some(rendered.content_type),
    )
    .await?;

    let generated_at = Utc::now().to_rfc3339();
    {
        let _guard = config_lock().lock().await;
        let mut latest_cfg = load_config(state).await?;
        let entry = latest_cfg
            .targets
            .entry(descriptor.target_key.clone())
            .or_default();
        if let Some(ov) = save_overrides {
            merge_override_params_into_target_config(entry, ov)?;
        }
        entry.last_generated_tag = Some(image_tag.clone());
        entry.last_generated_at = Some(generated_at);
        save_config(state, &latest_cfg).await?;
    }

    state.invalidate_media_read_cache().await;
    state.broadcast_image_change(descriptor.target_id);

    Ok(GeneratedCoverOutcome {
        target_key: descriptor.target_key.clone(),
        image_tag,
        width: rendered.width,
        height: rendered.height,
        palette_hex: rendered.palette_hex,
    })
}

fn merge_override_params_into_target_config(
    entry: &mut CoverTargetConfig,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    merge_style_overrides_into_target_config(entry, ov)?;
    merge_typography_overrides_into_target_config(entry, ov)?;
    if let Some(ref pinned) = ov.pinned_item_ids {
        entry.pinned_item_ids = pinned.iter().copied().filter(|&id| id > 0).collect();
    }
    if let Some(ref excluded) = ov.excluded_item_ids {
        entry.excluded_item_ids = excluded.iter().copied().filter(|&id| id > 0).collect();
    }
    Ok(())
}

fn merge_style_overrides_into_target_config(
    entry: &mut CoverTargetConfig,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    if let Some(template) = ov.template {
        entry.template = Some(template);
    }
    if let Some(aspect_ratio) = ov.aspect_ratio {
        entry.aspect_ratio = Some(aspect_ratio);
    }
    if let Some(selection_mode) = ov.selection_mode {
        entry.selection_mode = Some(selection_mode);
    }
    if let Some(color_mode) = ov.color_mode {
        entry.color_mode = Some(color_mode);
    }
    if let Some(ref bg_color) = ov.bg_color {
        entry.bg_color = Some(validate_hex_color(bg_color, "BgColor")?);
    }
    Ok(())
}

fn merge_typography_overrides_into_target_config(
    entry: &mut CoverTargetConfig,
    ov: &CoverOverrideParams,
) -> AppResult<()> {
    if let Some(ref title) = ov.title {
        let trimmed = title.trim();
        entry.title = (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(ref subtitle) = ov.subtitle {
        let trimmed = subtitle.trim();
        entry.subtitle = (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(ref font) = ov.font {
        entry.font = Some(validate_font_id(font, "Font")?);
    }
    if let Some(ref english_font) = ov.english_font {
        entry.english_font = Some(validate_font_id(english_font, "EnglishFont")?);
    }
    if let Some(font_scale) = ov.font_scale {
        entry.font_scale = Some(font_scale);
    }
    Ok(())
}

pub async fn generate_batch_covers(
    state: &AppState,
    target_keys: Option<Vec<String>>,
    force: bool,
    cancel_rx: Option<watch::Receiver<bool>>,
    task_key: Option<&str>,
) -> AppResult<BatchGenerateOutcome> {
    let _batch_guard = batch_lock().lock().await;
    let initial_cfg = load_config(state).await?;
    let all_targets = list_targets(state, &initial_cfg).await?;
    let mut outcome = BatchGenerateOutcome::default();

    let selected_targets = select_batch_targets(all_targets, target_keys, &mut outcome)?;
    let total = selected_targets.len();
    for (idx, target) in selected_targets.into_iter().enumerate() {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        process_single_batch_target(state, target, force, cancel_rx.as_ref(), &mut outcome).await;
        if let Some(key) = task_key
            && total > 0
        {
            let pct = ((idx + 1) as f32 / total as f32) * 100.0;
            let _ = emby_db::repo::tasks::set_progress_by_key(&state.db, key, pct).await;
        }
    }

    if let Some(key) = task_key
        && !cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
    {
        let _ = emby_db::repo::tasks::set_progress_by_key(&state.db, key, 100.0).await;
    }

    Ok(outcome)
}

fn select_batch_targets(
    all_targets: Vec<CoverTargetSummary>,
    requested_keys: Option<Vec<String>>,
    outcome: &mut BatchGenerateOutcome,
) -> AppResult<Vec<CoverTargetSummary>> {
    let Some(raw_keys) = requested_keys else {
        return Ok(all_targets);
    };
    let canonical_keys = parse_and_dedupe_target_keys(&raw_keys)?;
    let mut by_key: HashMap<String, CoverTargetSummary> = all_targets
        .into_iter()
        .map(|summary| (summary.target_key.clone(), summary))
        .collect();
    let mut selected = Vec::with_capacity(canonical_keys.len());
    for key in canonical_keys {
        if let Some(summary) = by_key.remove(&key) {
            selected.push(summary);
        } else {
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: key.clone(),
                name: key,
                status: BatchItemStatus::Failed,
                image_tag: None,
                error: Some("Target not found".to_string()),
            });
        }
    }
    Ok(selected)
}

async fn process_single_batch_target(
    state: &AppState,
    target: CoverTargetSummary,
    force: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
    outcome: &mut BatchGenerateOutcome,
) {
    // Hold the per-target lock across live-state check, render, and atomic
    // Primary image + `last_generated_tag` persistence so concurrent single-target
    // generations cannot tear `(Primary tag, last_generated_tag)` or clobber manual covers.
    let target_lock = target_cover_lock(&target.target_key);
    let _target_guard = target_lock.lock().await;

    // Re-read fresh config and current Primary image tag right before rendering
    // so concurrent exclusions or manual cover uploads are never clobbered.
    let live_check = inspect_live_batch_guard(state, &target).await;
    let (fresh_cfg, is_excluded, live_tag, is_manual) = match live_check {
        Ok(tuple) => tuple,
        Err(error) => {
            warn!(
                target_key = %target.target_key,
                %error,
                "Failed to refresh live cover state before batch render"
            );
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Failed,
                image_tag: target.current_image_tag,
                error: Some(error.to_string()),
            });
            return;
        }
    };

    if is_excluded {
        outcome.skipped_excluded += 1;
        outcome.results.push(BatchItemOutcome {
            target_key: target.target_key,
            name: target.name,
            status: BatchItemStatus::SkippedExcluded,
            image_tag: live_tag,
            error: None,
        });
        return;
    }

    if !force && fresh_cfg.respect_manual_covers && is_manual {
        outcome.skipped_manual += 1;
        outcome.results.push(BatchItemOutcome {
            target_key: target.target_key,
            name: target.name,
            status: BatchItemStatus::SkippedManual,
            image_tag: live_tag,
            error: None,
        });
        return;
    }

    let result: AppResult<_> = async {
        let descriptor = resolve_target_descriptor(state, &target.target_key).await?;
        let rendered = render_for_descriptor(state, &descriptor, &fresh_cfg, None).await?;
        if cancel_rx.is_some_and(|rx| *rx.borrow()) {
            return Ok(None);
        }
        // Final TOCTOU check before persisting in case a manual cover landed during render.
        let (post_cfg, post_excluded, post_tag, post_manual) =
            inspect_live_batch_guard(state, &target).await?;
        if post_excluded {
            return Ok(Some(Err((BatchItemStatus::SkippedExcluded, post_tag))));
        }
        if !force && post_cfg.respect_manual_covers && post_manual {
            return Ok(Some(Err((BatchItemStatus::SkippedManual, post_tag))));
        }
        let generated = apply_rendered_cover(state, &descriptor, rendered, None).await?;
        Ok(Some(Ok(generated)))
    }
    .await;

    match result {
        Ok(None) => {}
        Ok(Some(Ok(generated))) => {
            outcome.generated += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Generated,
                image_tag: Some(generated.image_tag),
                error: None,
            });
        }
        Ok(Some(Err((status, tag)))) => {
            match status {
                BatchItemStatus::SkippedExcluded => outcome.skipped_excluded += 1,
                BatchItemStatus::SkippedManual => outcome.skipped_manual += 1,
                _ => {}
            }
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status,
                image_tag: tag,
                error: None,
            });
        }
        Err(error) => {
            warn!(
                target_key = %target.target_key,
                %error,
                "Failed to generate cover in batch run"
            );
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Failed,
                image_tag: live_tag,
                error: Some(error.to_string()),
            });
        }
    }
}

async fn inspect_live_batch_guard(
    state: &AppState,
    target: &CoverTargetSummary,
) -> AppResult<(CoverGeneratorConfig, bool, Option<String>, bool)> {
    let cfg = load_config(state).await?;
    let target_cfg = cfg.targets.get(&target.target_key);
    let is_excluded = target_cfg.is_some_and(|t| t.excluded)
        || cfg
            .excluded_target_keys
            .iter()
            .any(|k| k == &target.target_key);
    let owner_type = match target.kind {
        CoverTargetKind::Library => "Library",
        CoverTargetKind::Collection => "Collection",
    };
    let live_tag = emby_db::repo::images::get_owner_image_path_and_tag(
        &state.db, owner_type, target.id, "Primary", 0,
    )
    .await?
    .map(|(_, tag)| tag);
    let last_generated_tag = target_cfg.and_then(|t| t.last_generated_tag.as_deref());
    let has_manual_cover = match live_tag.as_deref() {
        Some(tag) if !tag.is_empty() => last_generated_tag != Some(tag),
        _ => false,
    };
    Ok((cfg, is_excluded, live_tag, has_manual_cover))
}

// ── Custom Font Storage ───────────────────────────────────────────────────────

pub async fn list_fonts(data_dir: &Path) -> AppResult<Vec<CoverFontInfo>> {
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || list_available_fonts(&dir))
        .await
        .map_err(|error| AppError::InternalError(format!("Font listing task failed: {error}")))
}

pub async fn save_custom_font(
    data_dir: &Path,
    raw_filename: &str,
    bytes: Vec<u8>,
) -> AppResult<CoverFontInfo> {
    let clean_name =
        sanitize_custom_font_filename(raw_filename).map_err(AppError::ValidationError)?;
    let _permit = cover_render_semaphore()
        .acquire()
        .await
        .map_err(|_| AppError::InternalError("Cover render semaphore closed".into()))?;
    let bytes = tokio::task::spawn_blocking(move || validate_font_bytes(&bytes).map(|()| bytes))
        .await
        .map_err(|error| AppError::InternalError(format!("Font validation task failed: {error}")))?
        .map_err(AppError::ValidationError)?;
    drop(_permit);

    let fonts_dir = data_dir.join("fonts");
    tokio::fs::create_dir_all(&fonts_dir).await?;
    let final_path = fonts_dir.join(&clean_name);
    let temp_path = fonts_dir.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut temp_guard = crate::temp_file::TempFileGuard::new(temp_path.clone());
    tokio::fs::write(&temp_path, &bytes).await?;
    tokio::fs::rename(&temp_path, &final_path).await?;
    temp_guard.disarm();
    evict_cached_font(&final_path);

    let display_name = Path::new(&clean_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or(&clean_name)
        .to_string();

    Ok(CoverFontInfo {
        id: format!("{CUSTOM_FONT_PREFIX}{clean_name}"),
        name: display_name,
        file_name: clean_name,
        builtin: false,
        supports_cjk: true,
        available: true,
    })
}

pub async fn delete_custom_font(data_dir: &Path, raw_filename_or_id: &str) -> AppResult<String> {
    let clean_name = parse_deletable_custom_font_filename(raw_filename_or_id)?;
    let path: PathBuf = data_dir.join("fonts").join(&clean_name);
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {
            evict_cached_font(&path);
            Ok(format!("{CUSTOM_FONT_PREFIX}{clean_name}"))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Err(AppError::NotFound(format!(
            "Custom font '{clean_name}' not found"
        ))),
        Err(error) => Err(AppError::IoError(error)),
    }
}

pub async fn cleanup_deleted_font_references(state: &AppState, font_id: &str) -> AppResult<()> {
    let _guard = config_lock().lock().await;
    let mut cfg = load_config(state).await?;
    let mut changed = false;

    if cfg.default_font == font_id {
        cfg.default_font = DEFAULT_COVER_FONT.to_string();
        changed = true;
    }
    if cfg.default_english_font == font_id {
        cfg.default_english_font = DEFAULT_COVER_ENGLISH_FONT.to_string();
        changed = true;
    }
    for target in cfg.targets.values_mut() {
        if target.font.as_deref() == Some(font_id) {
            target.font = None;
            changed = true;
        }
        if target.english_font.as_deref() == Some(font_id) {
            target.english_font = None;
            changed = true;
        }
    }
    if changed {
        save_config(state, &cfg).await?;
    }
    Ok(())
}

fn parse_deletable_custom_font_filename(raw: &str) -> AppResult<String> {
    let stripped = raw.strip_prefix(CUSTOM_FONT_PREFIX).unwrap_or(raw);
    sanitize_custom_font_filename(stripped).map_err(AppError::ValidationError)
}

// ── Validation & Parsing Helpers ──────────────────────────────────────────────

fn parse_target_key_checked(raw: &str) -> AppResult<(CoverTargetKind, i64)> {
    parse_cover_target_key(raw.trim()).ok_or_else(|| {
        AppError::ValidationError(format!(
            "Invalid TargetKey '{raw}': expected 'library:<id>' or 'collection:<id>'"
        ))
    })
}

fn parse_and_dedupe_target_keys(raw_keys: &[String]) -> AppResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_keys.len());
    for raw in raw_keys {
        let (kind, id) = parse_target_key_checked(raw)?;
        let canonical = format_cover_target_key(kind, id);
        if seen.insert(canonical.clone()) {
            out.push(canonical);
        }
    }
    Ok(out)
}

pub fn parse_positive_item_ids(values: &[String], field_name: &str) -> AppResult<Vec<i64>> {
    let mut ids = Vec::with_capacity(values.len());
    let mut seen = HashSet::new();
    for raw in values {
        let trimmed = raw.trim();
        let id = trimmed
            .parse::<i64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                AppError::ValidationError(format!(
                    "Invalid {field_name} ID '{raw}': must be a positive integer"
                ))
            })?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn validate_hex_color(raw: &str, field_name: &str) -> AppResult<String> {
    normalize_hex_color_flexible(raw).ok_or_else(|| {
        AppError::ValidationError(format!(
            "Invalid {field_name} '{raw}': expected a 6-digit #RRGGBB hex color"
        ))
    })
}

fn normalize_hex_color_flexible(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(exact) = normalize_hex_color(trimmed) {
        return Some(exact);
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 4 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        let r = bytes[1] as char;
        let g = bytes[2] as char;
        let b = bytes[3] as char;
        return Some(format!("#{r}{r}{g}{g}{b}{b}").to_ascii_uppercase());
    }
    None
}

fn validate_font_id(raw: &str, field_name: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::ValidationError(format!(
            "{field_name} must not be empty"
        )));
    }
    if let Some(custom_res) = parse_custom_font_id(trimmed) {
        let clean = custom_res.map_err(AppError::ValidationError)?;
        return Ok(format!("{CUSTOM_FONT_PREFIX}{clean}"));
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        Ok(trimmed.to_ascii_lowercase())
    } else {
        Err(AppError::ValidationError(format!(
            "Invalid {field_name} '{raw}'"
        )))
    }
}

// ── DTO Conversions ───────────────────────────────────────────────────────────

pub fn template_to_dto(value: CoverTemplate) -> CoverTemplateDto {
    match value {
        CoverTemplate::DiagonalCollage => CoverTemplateDto::DiagonalCollage,
        CoverTemplate::LayeredFan => CoverTemplateDto::LayeredFan,
        CoverTemplate::HeroBackdrop => CoverTemplateDto::HeroBackdrop,
        CoverTemplate::GridCollage => CoverTemplateDto::GridCollage,
    }
}

pub fn template_from_dto(value: CoverTemplateDto) -> CoverTemplate {
    match value {
        CoverTemplateDto::DiagonalCollage => CoverTemplate::DiagonalCollage,
        CoverTemplateDto::LayeredFan => CoverTemplate::LayeredFan,
        CoverTemplateDto::HeroBackdrop => CoverTemplate::HeroBackdrop,
        CoverTemplateDto::GridCollage => CoverTemplate::GridCollage,
    }
}

pub fn aspect_ratio_to_dto(value: CoverAspectRatio) -> CoverAspectRatioDto {
    match value {
        CoverAspectRatio::Landscape16x9 => CoverAspectRatioDto::Landscape16x9,
        CoverAspectRatio::Portrait2x3 => CoverAspectRatioDto::Portrait2x3,
    }
}

pub fn aspect_ratio_from_dto(value: CoverAspectRatioDto) -> CoverAspectRatio {
    match value {
        CoverAspectRatioDto::Landscape16x9 => CoverAspectRatio::Landscape16x9,
        CoverAspectRatioDto::Portrait2x3 => CoverAspectRatio::Portrait2x3,
    }
}

pub fn selection_mode_to_dto(value: CoverSelectionMode) -> CoverSelectionModeDto {
    match value {
        CoverSelectionMode::TopRated => CoverSelectionModeDto::TopRated,
        CoverSelectionMode::RecentlyAdded => CoverSelectionModeDto::RecentlyAdded,
        CoverSelectionMode::Random => CoverSelectionModeDto::Random,
    }
}

pub fn selection_mode_from_dto(value: CoverSelectionModeDto) -> CoverSelectionMode {
    match value {
        CoverSelectionModeDto::TopRated => CoverSelectionMode::TopRated,
        CoverSelectionModeDto::RecentlyAdded => CoverSelectionMode::RecentlyAdded,
        CoverSelectionModeDto::Random => CoverSelectionMode::Random,
    }
}

pub fn color_mode_to_dto(value: CoverColorMode) -> CoverColorModeDto {
    match value {
        CoverColorMode::AutoPalette => CoverColorModeDto::AutoPalette,
        CoverColorMode::Custom => CoverColorModeDto::Custom,
    }
}

pub fn color_mode_from_dto(value: CoverColorModeDto) -> CoverColorMode {
    match value {
        CoverColorModeDto::AutoPalette => CoverColorMode::AutoPalette,
        CoverColorModeDto::Custom => CoverColorMode::Custom,
    }
}

pub fn font_scale_to_dto(value: CoverFontScale) -> CoverFontScaleDto {
    match value {
        CoverFontScale::Compact => CoverFontScaleDto::Compact,
        CoverFontScale::Standard => CoverFontScaleDto::Standard,
        CoverFontScale::Large => CoverFontScaleDto::Large,
    }
}

pub fn font_scale_from_dto(value: CoverFontScaleDto) -> CoverFontScale {
    match value {
        CoverFontScaleDto::Compact => CoverFontScale::Compact,
        CoverFontScaleDto::Standard => CoverFontScale::Standard,
        CoverFontScaleDto::Large => CoverFontScale::Large,
    }
}

pub fn image_format_to_dto(value: CoverImageFormat) -> CoverImageFormatDto {
    match value {
        CoverImageFormat::Jpeg => CoverImageFormatDto::Jpeg,
        CoverImageFormat::Webp => CoverImageFormatDto::Webp,
    }
}

pub fn image_format_from_dto(value: CoverImageFormatDto) -> CoverImageFormat {
    match value {
        CoverImageFormatDto::Jpeg => CoverImageFormat::Jpeg,
        CoverImageFormatDto::Webp => CoverImageFormat::Webp,
    }
}

pub fn target_kind_to_dto(value: CoverTargetKind) -> CoverTargetKindDto {
    match value {
        CoverTargetKind::Library => CoverTargetKindDto::Library,
        CoverTargetKind::Collection => CoverTargetKindDto::Collection,
    }
}

pub fn font_info_to_dto(info: CoverFontInfo) -> CoverFontInfoDto {
    CoverFontInfoDto {
        id: info.id,
        name: info.name,
        is_custom: !info.builtin,
        is_latin_only: !info.supports_cjk,
        available: info.available,
        file_name: (!info.file_name.is_empty()).then_some(info.file_name),
    }
}

pub fn target_config_to_dto(cfg: CoverTargetConfig) -> CoverTargetConfigDto {
    CoverTargetConfigDto {
        template: cfg.template.map(template_to_dto),
        aspect_ratio: cfg.aspect_ratio.map(aspect_ratio_to_dto),
        title: cfg.title,
        subtitle: cfg.subtitle,
        font: cfg.font,
        english_font: cfg.english_font,
        font_scale: cfg.font_scale.map(font_scale_to_dto),
        selection_mode: cfg.selection_mode.map(selection_mode_to_dto),
        color_mode: cfg.color_mode.map(color_mode_to_dto),
        bg_color: cfg.bg_color,
        pinned_item_ids: cfg
            .pinned_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        excluded_item_ids: cfg
            .excluded_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        last_generated_tag: cfg.last_generated_tag,
        last_generated_at: cfg.last_generated_at,
        excluded: cfg.excluded,
    }
}

pub fn target_summary_to_dto(summary: CoverTargetSummary) -> CoverTargetSummaryDto {
    CoverTargetSummaryDto {
        target_key: summary.target_key,
        kind: target_kind_to_dto(summary.kind),
        id: summary.id.to_string(),
        name: summary.name,
        collection_type: summary.collection_type,
        is_virtual: summary.is_virtual,
        default_aspect_ratio: aspect_ratio_to_dto(summary.default_aspect_ratio),
        default_subtitle: summary.default_subtitle,
        has_primary_image: summary.has_primary_image,
        is_generated_cover: summary.is_generated_cover,
        has_manual_cover: summary.has_manual_cover,
        current_image_tag: summary.current_image_tag,
        config: target_config_to_dto(summary.config),
    }
}

pub fn build_config_response(
    cfg: &CoverGeneratorConfig,
    targets: Vec<CoverTargetSummary>,
    fonts: Vec<CoverFontInfo>,
) -> CoverGeneratorConfigResponse {
    CoverGeneratorConfigResponse {
        default_template: template_to_dto(cfg.default_template),
        default_font: cfg.default_font.clone(),
        default_english_font: cfg.default_english_font.clone(),
        default_font_scale: font_scale_to_dto(cfg.default_font_scale),
        default_selection_mode: selection_mode_to_dto(cfg.default_selection_mode),
        default_color_mode: color_mode_to_dto(cfg.default_color_mode),
        default_bg_color: cfg.default_bg_color.clone(),
        default_output_format: image_format_to_dto(cfg.default_output_format),
        respect_manual_covers: cfg.respect_manual_covers,
        excluded_target_keys: cfg.excluded_target_keys.clone(),
        fonts: fonts.into_iter().map(font_info_to_dto).collect(),
        targets: targets.into_iter().map(target_summary_to_dto).collect(),
    }
}

pub fn preview_request_to_params(req: CoverPreviewRequest) -> AppResult<CoverOverrideParams> {
    let pinned_item_ids = req
        .pinned_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "PinnedItemIds"))
        .transpose()?;
    let excluded_item_ids = req
        .excluded_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "ExcludedItemIds"))
        .transpose()?;
    Ok(CoverOverrideParams {
        target_key: req.target_key,
        template: req.template.map(template_from_dto),
        aspect_ratio: req.aspect_ratio.map(aspect_ratio_from_dto),
        title: req.title,
        subtitle: req.subtitle,
        font: req.font,
        english_font: req.english_font,
        font_scale: req.font_scale.map(font_scale_from_dto),
        selection_mode: req.selection_mode.map(selection_mode_from_dto),
        color_mode: req.color_mode.map(color_mode_from_dto),
        bg_color: req.bg_color,
        output_format: req.output_format.map(image_format_from_dto),
        pinned_item_ids,
        excluded_item_ids,
        random_seed: req.random_seed,
    })
}

pub fn generate_request_to_params(req: CoverGenerateRequest) -> AppResult<GenerateCoverParams> {
    let pinned_item_ids = req
        .pinned_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "PinnedItemIds"))
        .transpose()?;
    let excluded_item_ids = req
        .excluded_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "ExcludedItemIds"))
        .transpose()?;
    Ok(GenerateCoverParams {
        overrides: CoverOverrideParams {
            target_key: req.target_key,
            template: req.template.map(template_from_dto),
            aspect_ratio: req.aspect_ratio.map(aspect_ratio_from_dto),
            title: req.title,
            subtitle: req.subtitle,
            font: req.font,
            english_font: req.english_font,
            font_scale: req.font_scale.map(font_scale_from_dto),
            selection_mode: req.selection_mode.map(selection_mode_from_dto),
            color_mode: req.color_mode.map(color_mode_from_dto),
            bg_color: req.bg_color,
            output_format: req.output_format.map(image_format_from_dto),
            pinned_item_ids,
            excluded_item_ids,
            random_seed: req.random_seed,
        },
        save_config: req.save_config,
    })
}

pub fn generated_outcome_to_dto(outcome: GeneratedCoverOutcome) -> CoverGenerateResponse {
    CoverGenerateResponse {
        target_key: outcome.target_key,
        image_tag: outcome.image_tag,
        width: outcome.width,
        height: outcome.height,
        palette_hex: outcome.palette_hex,
    }
}

pub fn batch_outcome_to_dto(outcome: BatchGenerateOutcome) -> CoverBatchGenerateResponse {
    let results = outcome
        .results
        .into_iter()
        .map(|item| CoverBatchItemResultDto {
            target_key: item.target_key,
            name: item.name,
            status: match item.status {
                BatchItemStatus::Generated => CoverBatchItemStatusDto::Generated,
                BatchItemStatus::SkippedManual => CoverBatchItemStatusDto::SkippedManual,
                BatchItemStatus::SkippedExcluded => CoverBatchItemStatusDto::SkippedExcluded,
                BatchItemStatus::Failed => CoverBatchItemStatusDto::Failed,
            },
            image_tag: item.image_tag,
            error: item.error,
        })
        .collect();
    CoverBatchGenerateResponse {
        generated: outcome.generated,
        skipped_manual: outcome.skipped_manual,
        skipped_excluded: outcome.skipped_excluded,
        failed: outcome.failed,
        results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_normalizer_accepts_short_and_long_hex_and_rejects_invalid() {
        assert_eq!(
            normalize_hex_color_flexible("#182235"),
            Some("#182235".to_string())
        );
        assert_eq!(
            normalize_hex_color_flexible(" #abc "),
            Some("#AABBCC".to_string())
        );
        assert_eq!(normalize_hex_color_flexible("#12345"), None);
        assert_eq!(normalize_hex_color_flexible("not-a-hex"), None);
    }

    #[test]
    fn deterministic_shuffle_reproduces_order_per_seed() {
        let mut first = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let mut second = first.clone();
        let mut third = first.clone();
        deterministic_shuffle(&mut first, 42);
        deterministic_shuffle(&mut second, 42);
        deterministic_shuffle(&mut third, 43);
        assert_eq!(first, second);
        assert_ne!(first, third);
    }

    #[test]
    fn target_summary_detects_manual_vs_generated_covers() {
        let mut cfg = CoverGeneratorConfig::default();
        cfg.targets.insert(
            "library:10".to_string(),
            CoverTargetConfig {
                last_generated_tag: Some("gen-tag-1".to_string()),
                ..CoverTargetConfig::default()
            },
        );

        let generated = build_target_summary(
            &cfg,
            CoverTargetKind::Library,
            10,
            "华语电影".to_string(),
            Some("movies".to_string()),
            false,
            Some("gen-tag-1".to_string()),
        );
        assert!(generated.has_primary_image);
        assert!(generated.is_generated_cover);
        assert!(!generated.has_manual_cover);

        let manual = build_target_summary(
            &cfg,
            CoverTargetKind::Library,
            10,
            "华语电影".to_string(),
            Some("movies".to_string()),
            false,
            Some("manual-tag-2".to_string()),
        );
        assert!(manual.has_primary_image);
        assert!(!manual.is_generated_cover);
        assert!(manual.has_manual_cover);

        let empty = build_target_summary(
            &cfg,
            CoverTargetKind::Collection,
            20,
            "星际穿越合集".to_string(),
            None,
            false,
            None,
        );
        assert!(!empty.has_primary_image);
        assert!(!empty.is_generated_cover);
        assert!(!empty.has_manual_cover);
        assert_eq!(empty.default_aspect_ratio, CoverAspectRatio::Portrait2x3);
    }

    #[tokio::test]
    async fn custom_font_storage_rejects_traversal_and_invalid_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        assert!(
            save_custom_font(dir.path(), "../evil.ttf", b"not-a-font".to_vec())
                .await
                .is_err()
        );
        assert!(
            save_custom_font(dir.path(), "bad.ttf", b"not-a-font".to_vec())
                .await
                .is_err()
        );
        assert!(delete_custom_font(dir.path(), "../evil.ttf").await.is_err());
        assert!(delete_custom_font(dir.path(), "smiley-sans").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn per_target_cover_locks_share_canonical_key_and_isolate_distinct_targets() {
        let (k1, id1) = parse_target_key_checked(" library:010 ").unwrap();
        let (k2, id2) = parse_target_key_checked("library:10").unwrap();
        let key_a = format_cover_target_key(k1, id1);
        let key_b = format_cover_target_key(k2, id2);
        assert_eq!(key_a, "library:10");
        assert_eq!(key_a, key_b);

        let lock_a = target_cover_lock(&key_a);
        let lock_b = target_cover_lock(&key_b);
        let lock_other = target_cover_lock("collection:10");

        let _guard_a = lock_a.try_lock().expect("first acquire must succeed");
        assert!(
            lock_b.try_lock().is_err(),
            "same canonical target key must share the per-target async mutex"
        );
        assert!(
            lock_other.try_lock().is_ok(),
            "distinct target keys must not block one another"
        );
    }

    #[test]
    fn font_scale_wires_through_config_patch_and_request_params() {
        let mut cfg = CoverGeneratorConfig::default();
        assert_eq!(cfg.default_font_scale, CoverFontScale::Standard);

        let update_req = UpdateCoverGeneratorConfigRequest {
            default_font_scale: Some(CoverFontScaleDto::Large),
            ..UpdateCoverGeneratorConfigRequest::default()
        };
        apply_global_config_patch(&mut cfg, &update_req).unwrap();
        assert_eq!(cfg.default_font_scale, CoverFontScale::Large);

        let mut target_cfg = CoverTargetConfig::default();
        apply_target_config_patch(
            &mut target_cfg,
            CoverTargetConfigPatchDto {
                font_scale: Some(Some(CoverFontScaleDto::Compact)),
                ..CoverTargetConfigPatchDto::default()
            },
        )
        .unwrap();
        assert_eq!(target_cfg.font_scale, Some(CoverFontScale::Compact));

        apply_target_config_patch(
            &mut target_cfg,
            CoverTargetConfigPatchDto {
                font_scale: Some(None),
                ..CoverTargetConfigPatchDto::default()
            },
        )
        .unwrap();
        assert_eq!(target_cfg.font_scale, None);

        let resp = build_config_response(&cfg, Vec::new(), Vec::new());
        assert_eq!(resp.default_font_scale, CoverFontScaleDto::Large);

        let preview = preview_request_to_params(CoverPreviewRequest {
            target_key: "library:1".to_string(),
            font_scale: Some(CoverFontScaleDto::Compact),
            ..CoverPreviewRequest::default()
        })
        .unwrap();
        assert_eq!(preview.font_scale, Some(CoverFontScale::Compact));

        let generate = generate_request_to_params(CoverGenerateRequest {
            target_key: "collection:2".to_string(),
            font_scale: Some(CoverFontScaleDto::Large),
            ..CoverGenerateRequest::default()
        })
        .unwrap();
        assert_eq!(generate.overrides.font_scale, Some(CoverFontScale::Large));
    }
}
