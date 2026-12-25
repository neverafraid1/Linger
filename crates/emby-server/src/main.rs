//! Linlang server entry point.
//!
//! Startup sequence:
//! 1. Load configuration from environment
//! 2. Initialize tracing/logging
//! 3. Connect to PostgreSQL and run migrations
//! 4. Verify external dependencies (FFmpeg)
//! 5. Build AppState and ApiState
//! 6. Start FS watcher background task
//! 7. Start axum HTTP server with graceful shutdown

mod clouddrive_bridge;
mod discovery;
mod media_parser;
mod metadata_queue;
mod metadata_resume;
mod mount_guard;
mod scanner_service;
mod workers;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use emby_api::router::build_service;
use emby_api::state::{ApiState, LibraryScanRequest};
use emby_app::direct_link::{DIRECT_LINK_SETTING_KEY, DirectLinkLoadFailure, DirectLinkService};
use emby_app::types::ServerControl;
use emby_core::{
    cache::RedisCache,
    config::{
        AppConfig, DEFAULT_FS_WATCHER_CHANNEL_BUFFER, DEFAULT_ITEM_DETAIL_CACHE_LIMIT,
        DEFAULT_MAX_CONCURRENT_TRANSCODES, DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT,
        DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS, DEFAULT_SERVER_NAME,
        MAX_CONCURRENT_TRANSCODES_LIMIT, MAX_DATABASE_MAX_CONNECTIONS,
        MAX_IMAGE_RENDER_CONCURRENCY, MAX_ITEM_DETAIL_CACHE_LIMIT, MAX_ITEM_DTO_CONCURRENCY,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY, MIN_DATABASE_MAX_CONNECTIONS,
        MIN_ITEM_DETAIL_CACHE_LIMIT, auto_probe_concurrency, database_max_connections_env_override,
        default_image_render_concurrency, default_item_dto_concurrency,
        default_password_verification_concurrency, normalize_hardware_acceleration,
    },
    jobs::CancelReason,
    linlang_build_revision, linlang_version,
    redaction::RedactingLineWriter,
    state::{AppState, FsEvent, non_empty_config_value},
};
use emby_db::pool::{create_pool, run_migrations};
use emby_media::hardware::detect_hardware_acceleration;
use emby_media::transcode::TranscodeManager;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{error, info, warn};
use tracing_appender::{non_blocking::WorkerGuard, rolling};
use tracing_subscriber::{
    EnvFilter, Registry, fmt::time::LocalTime, layer::SubscriberExt, reload,
    util::SubscriberInitExt,
};

use crate::scanner_service::{cancel_queued_scheduled_tasks, start_fs_watcher};
use crate::workers::{
    prune_rolled_logs, resolve_log_retention_days, start_activity_updater,
    start_daily_maintenance_worker, start_log_retention_worker,
    start_orphaned_image_cache_retention_worker, start_playback_progress_updater,
    start_rendered_image_cache_retention_worker, start_scheduled_task_runner, wait_for_shutdown,
};

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL_ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(not(target_env = "msvc"))]
#[repr(transparent)]
struct JemallocConf(*const std::ffi::c_char);

// SAFETY: Points to a static NUL-terminated ASCII configuration string read-only
// by jemalloc during early process initialization.
#[cfg(not(target_env = "msvc"))]
unsafe impl Sync for JemallocConf {}

/// Default jemalloc runtime configuration on Linux.
///
/// With `override_allocator_on_supported_platforms` enabled, `tikv-jemalloc-sys`
/// builds unprefixed symbols on Linux so both Rust allocations and C FFI
/// allocations (e.g. libavformat/libavcodec) route through jemalloc, reading
/// this `malloc_conf` symbol. `thp:never` asks jemalloc to issue
/// `MADV_NOHUGEPAGE` on extents before `main()` runs.
#[cfg(target_os = "linux")]
#[unsafe(export_name = "malloc_conf")]
#[used]
static MALLOC_CONF: JemallocConf = JemallocConf(
    c"background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:2,thp:never".as_ptr(),
);

#[cfg(all(
    not(target_env = "msvc"),
    not(target_os = "linux"),
    not(any(
        target_os = "android",
        target_os = "dragonfly",
        target_vendor = "apple",
        target_os = "aix",
        target_os = "windows"
    ))
))]
#[unsafe(export_name = "malloc_conf")]
#[used]
static MALLOC_CONF: JemallocConf = JemallocConf(
    c"background_thread:true,dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:2".as_ptr(),
);

#[cfg(target_vendor = "apple")]
#[unsafe(export_name = "_rjem_malloc_conf")]
#[used]
static MALLOC_CONF: JemallocConf =
    JemallocConf(c"dirty_decay_ms:5000,muzzy_decay_ms:5000,narenas:2".as_ptr());

/// Best-effort process-wide opt-out from Linux Transparent Huge Pages so a host
/// configured with THP=`[always]` does not pin 2 MiB huge pages on small heap
/// fragments.
fn disable_transparent_huge_pages() {
    #[cfg(target_os = "linux")]
    // SAFETY: `PR_SET_THP_DISABLE` takes no pointer arguments and toggles the
    // process THP-disable flag for subsequent anonymous mappings.
    unsafe {
        let _ = libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
}

mod episode_catch_up;
mod intro_detection;
mod video_previews;

async fn connect_database(config: &AppConfig) -> emby_db::PgPool {
    // 3. Connect to PostgreSQL
    info!("Connecting to PostgreSQL...");
    match create_pool(&config.database_url, config.database_max_connections).await {
        Ok(pool) => {
            info!(
                max_connections = config.database_max_connections,
                "Database connection pool established"
            );
            pool
        }
        Err(error) => {
            error!("FATAL: Cannot connect to database: {error}");
            std::process::exit(1);
        }
    }
}

async fn migrate_database(pool: &emby_db::PgPool) {
    // 4. Run migrations
    info!("Running database migrations...");
    if let Err(error) = run_migrations(pool).await {
        error!("FATAL: Database migration failed: {error}");
        std::process::exit(1);
    }
    info!("Database migrations complete");
}

pub(crate) async fn initialize_scheduled_tasks(
    pool: &emby_db::PgPool,
) -> emby_core::error::AppResult<()> {
    use emby_db::repo::tasks;

    tasks::ensure_builtin_tasks(pool).await?;
    tasks::recover_interrupted_tasks(pool).await?;
    tasks::initialize_next_runs(pool).await
}

async fn recover_startup_jobs_and_tasks(pool: &emby_db::PgPool) {
    match emby_db::repo::import_jobs::cancel_interrupted(pool).await {
        Ok(count) if count > 0 => warn!(
            count,
            "Marked interrupted Emby import jobs as cancelled (SERVER_SHUTDOWN)"
        ),
        Ok(_) => {}
        Err(error) => {
            error!("FATAL: Cannot recover interrupted Emby import jobs: {error}");
            std::process::exit(1);
        }
    }
    // Recovery must finish before either HTTP or the scheduler can claim a new run.
    if let Err(error) = initialize_scheduled_tasks(pool).await {
        error!("FATAL: Cannot initialize scheduled tasks: {error}");
        std::process::exit(1);
    }
}

async fn run_startup_backfills(pool: &emby_db::PgPool) {
    recover_startup_jobs_and_tasks(pool).await;
    match emby_db::repo::people::backfill_people_from_entity_credits(pool).await {
        Ok(inserted) if inserted > 0 => info!(inserted, "Backfilled missing canonical people"),
        Ok(_) => {}
        Err(error) => {
            error!("FATAL: Cannot backfill canonical people: {error}");
            std::process::exit(1);
        }
    }
}

async fn maybe_resize_database_pool(
    config: &mut AppConfig,
    pool: &mut emby_db::PgPool,
    settings: &std::collections::HashMap<String, String>,
) {
    if database_max_connections_env_override().is_some() {
        return;
    }
    let Some(configured_max) = settings
        .get("database_max_connections")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| {
            (MIN_DATABASE_MAX_CONNECTIONS..=MAX_DATABASE_MAX_CONNECTIONS).contains(value)
        })
        .filter(|value| *value != config.database_max_connections)
    else {
        return;
    };
    match create_pool(&config.database_url, configured_max).await {
        Ok(resized_pool) => {
            pool.close().await;
            *pool = resized_pool;
            config.database_max_connections = configured_max;
            info!(
                max_connections = configured_max,
                "Applied persisted PostgreSQL pool size"
            );
        }
        Err(error) => {
            warn!(
                requested = configured_max,
                %error,
                "Cannot resize PostgreSQL pool to persisted setting; keeping bootstrap pool"
            );
        }
    }
}

async fn initialize_storage(
    config: &mut AppConfig,
) -> (
    emby_db::PgPool,
    Option<std::collections::HashMap<String, String>>,
) {
    let mut pool = connect_database(config).await;
    migrate_database(&pool).await;
    run_startup_backfills(&pool).await;

    // 5. Verify FFmpeg
    verify_ffmpeg(&config.ffmpeg_path);

    // 6. Create required directories
    if let Err(error) = create_dirs(config).await {
        error!("FATAL: Cannot create required data directories: {error}");
        std::process::exit(1);
    }
    // 7. Load persisted runtime settings from PostgreSQL once so database pool
    // sizing and runtime concurrency gates are configured before building state.
    let settings = match emby_db::repo::settings::get_all(&pool).await {
        Ok(settings) => {
            maybe_resize_database_pool(config, &mut pool, &settings).await;
            Some(settings)
        }
        Err(error) => {
            error!(
                %error,
                "Cannot load initial settings. Scanner deletions suspended. \
                 Direct-link policy will retry before passthrough"
            );
            None
        }
    };
    (pool, settings)
}

async fn initialize_posterizarr(state: &ApiState, settings_loaded: bool, raw: Option<&str>) {
    if state
        .posterizarr
        .load_persisted(state, settings_loaded, raw)
        .await
        .is_err()
    {
        warn!("Posterizarr disabled until settings reload succeeds");
    }
}

fn initialize_direct_link(service: &DirectLinkService, settings_loaded: bool, raw: Option<&str>) {
    if !settings_loaded {
        service.mark_load_failed(DirectLinkLoadFailure::DatabaseUnavailable);
    } else if let Err(err) = service.apply_persisted(raw) {
        // Deserialization messages can include values from the stored credentials.
        error!(
            line = err.line(),
            column = err.column(),
            "Malformed persisted direct-link configuration in server_settings"
        );
    }
}

fn apply_delete_settings(
    rt: &mut emby_core::state::RuntimeConfig,
    settings: &std::collections::HashMap<String, String>,
) {
    rt.scan_delete_protect_min_items = settings
        .get("scan_delete_protect_min_items")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS);
    rt.scan_delete_protect_max_ratio_percent = settings
        .get("scan_delete_protect_max_ratio_percent")
        .and_then(|v| v.parse::<u8>().ok())
        .map(|v| v.min(100))
        .unwrap_or(DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT);
}

async fn load_runtime_config(
    app_state: &AppState,
    settings: &std::collections::HashMap<String, String>,
    settings_loaded: bool,
    hardware_preference: &str,
) {
    let mut rt = app_state.runtime_config.write().await;
    if let Some(v) = settings.get("tmdb_api_key") {
        rt.tmdb_api_key = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("tvdb_api_key") {
        rt.tvdb_api_key = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("fanart_api_key") {
        rt.fanart_api_key = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("bangumi_access_token") {
        rt.bangumi_access_token = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("opensubtitles_api_key") {
        rt.opensubtitles_api_key = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("opensubtitles_username") {
        rt.opensubtitles_username = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("opensubtitles_password") {
        rt.opensubtitles_password = non_empty_config_value(Some(v.clone()));
    }
    if let Some(v) = settings.get("server_name") {
        rt.server_name = Some(v.clone());
    }
    if let Some(v) = settings.get("preferred_metadata_language") {
        rt.preferred_metadata_language = Some(v.clone());
    }
    if let Some(v) = settings.get("metadata_country_code") {
        rt.metadata_country_code = Some(v.clone());
    }
    if let Some(v) = settings.get("http_proxy")
        && !v.is_empty()
    {
        rt.http_proxy = Some(v.clone());
    }
    rt.hardware_acceleration = hardware_preference.to_string();
    rt.allow_hw_transcode_software_fallback = settings
        .get("configuration_section_Encoding_AllowHwTranscodeSoftwareFallback")
        .is_some_and(|v| v == "true");
    rt.enable_subtitle_extraction = settings
        .get("configuration_section_Encoding_EnableSubtitleExtraction")
        .is_some_and(|v| v == "true");
    rt.enable_on_the_fly_attachment_extraction = settings
        .get("configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction")
        .is_some_and(|v| v == "true");
    if settings_loaded {
        let local_networks = ["local_network_addresses", "local_network_subnets"]
            .into_iter()
            .filter_map(|key| settings.get(key))
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        rt.client_network = Some(emby_core::state::ClientNetworkConfig {
            is_behind_proxy: settings.get("is_behind_proxy").is_some_and(|v| v == "true"),
            local_networks,
        });
    }
    rt.discovery_enabled = settings
        .get("discovery_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);
    rt.discovery_advertise_url = settings
        .get("discovery_advertise_url")
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty());
    apply_delete_settings(&mut rt, settings);
    if let Some(raw_enhancements) = settings.get(emby_core::state::ENHANCEMENTS_SETTING_KEY) {
        rt.enhancements = emby_core::state::EnhancementConfig::from_json_str(raw_enhancements);
    }
    if let Some(raw_track_prefs) =
        settings.get(emby_core::state::PLAYBACK_TRACK_PREFERENCES_SETTING_KEY)
    {
        rt.playback_track_preferences =
            emby_core::state::PlaybackTrackPreferences::from_json_str(raw_track_prefs);
    }
    app_state.sync_enhancement_gates(&rt.enhancements);
    info!(
        "Runtime config loaded: tmdb_key={}, tvdb_key={}, fanart_key={}, bangumi_token={}, opensubtitles_key={}, proxy={}, hw_accel={}, lan_discovery={}",
        if rt.tmdb_api_key.is_some() {
            "set"
        } else {
            "not set"
        },
        if rt.tvdb_api_key.is_some() {
            "set"
        } else {
            "not set"
        },
        if rt.fanart_api_key.is_some() {
            "set"
        } else {
            "not set"
        },
        if rt.bangumi_access_token.is_some() {
            "set"
        } else {
            "not set"
        },
        if rt.opensubtitles_api_key.is_some() {
            "set"
        } else {
            "not set"
        },
        rt.http_proxy.as_deref().unwrap_or("none"),
        rt.hardware_acceleration,
        rt.discovery_enabled
    );
}

#[tokio::main]
async fn main() {
    disable_transparent_huge_pages();
    // 1. Load configuration
    let mut config = match AppConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FATAL: Failed to load configuration: {e}");
            std::process::exit(1);
        }
    };

    // 2. Initialize tracing (stdout + daily file + in-process admin WS log broadcast)
    let log_dir = config.data_dir.join("logs");
    let (log_filter, log_broadcast_tx, _log_guards) = init_tracing(&log_dir);

    info!(
        "Starting Linlang {} ({})",
        linlang_version(),
        linlang_build_revision()
    );
    info!("Server: {} ({})", DEFAULT_SERVER_NAME, config.server_id);
    info!(
        probe_concurrency = auto_probe_concurrency(),
        "Media probe concurrency configured"
    );

    let (pool, persisted_settings) = initialize_storage(&mut config).await;
    let settings_loaded = persisted_settings.is_some();
    let settings = persisted_settings.unwrap_or_default();

    // 8. Build AppState
    let redis_cache = match config.redis_url.as_deref().map(str::trim) {
        Some(url) if !url.is_empty() => {
            match RedisCache::connect(url, &config.redis_key_prefix).await {
                Ok(cache) => {
                    info!(key_prefix = %config.redis_key_prefix, "Connected to Redis shared cache");
                    Some(cache)
                }
                Err(error) => {
                    warn!(%error, "Cannot connect to Redis; continuing with local and PostgreSQL caches");
                    None
                }
            }
        }
        _ => None,
    };
    let (fs_event_tx, fs_event_rx) = mpsc::channel::<FsEvent>(DEFAULT_FS_WATCHER_CHANNEL_BUFFER);
    let (library_scan_tx, library_scan_rx) = mpsc::channel::<LibraryScanRequest>(8);
    let (webhook_tx, webhook_rx) = mpsc::channel::<emby_core::webhook::WebhookEvent>(1024);
    let (poster_tx, poster_rx) = mpsc::channel(2048);
    let (scrobble_tx, scrobble_rx) = mpsc::channel::<emby_core::scrobble::ScrobbleEvent>(512);
    let playback_reporting_queue = emby_core::playback_reporting::PlaybackReportingQueue::default();
    let (app_state, activity_rx, playback_progress_rx) = AppState::new(
        pool.clone(),
        config.clone(),
        fs_event_tx.clone(),
        redis_cache,
    );
    let app_state = app_state
        .with_log_broadcast(log_broadcast_tx)
        .with_webhook_sender(webhook_tx)
        .with_posterizarr_dispatch(poster_tx)
        .with_scrobble_sender(scrobble_tx)
        .with_playback_reporting_queue(playback_reporting_queue.clone());
    let item_detail_cache_limit = settings
        .get("item_detail_cache_limit")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (MIN_ITEM_DETAIL_CACHE_LIMIT..=MAX_ITEM_DETAIL_CACHE_LIMIT).contains(value))
        .unwrap_or(DEFAULT_ITEM_DETAIL_CACHE_LIMIT);
    app_state.set_item_detail_cache_limit(item_detail_cache_limit);
    let configured_log_level = settings.get("log_level").cloned();
    let log_retention_days = if settings_loaded {
        resolve_log_retention_days(Ok::<_, std::convert::Infallible>(
            settings.get("log_file_retention_days").cloned(),
        ))
    } else {
        warn!("Skipping startup log pruning because persisted settings could not be loaded");
        None
    };

    let hardware_preference = if let Some(raw) = settings.get("hardware_acceleration") {
        normalize_hardware_acceleration(raw)
    } else if settings
        .get("configuration_section_Encoding_EnableHardwareEncoding")
        .is_some_and(|value| value == "true")
    {
        "auto"
    } else {
        "none"
    };
    let max_concurrent_transcodes = settings
        .get("max_concurrent_transcodes")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=MAX_CONCURRENT_TRANSCODES_LIMIT).contains(value))
        .unwrap_or(DEFAULT_MAX_CONCURRENT_TRANSCODES);
    info!(max_concurrent_transcodes, "Configured transcode capacity");
    let transcode_manager = Arc::new(TranscodeManager::with_max_concurrent(
        config.ffmpeg_path.clone(),
        config.transcode_dir.clone(),
        max_concurrent_transcodes,
    ));
    let hardware_acceleration =
        detect_hardware_acceleration(&config.ffmpeg_path, hardware_preference).await;
    transcode_manager
        .set_hardware_acceleration(hardware_acceleration.clone())
        .await;
    match hardware_acceleration {
        Some(ref capabilities) => info!(
            backend = capabilities.backend.as_str(),
            codecs = ?capabilities.video_codecs,
            "Hardware transcoding enabled"
        ),
        None if hardware_preference == "none" => {
            info!("Hardware transcoding disabled (configure in admin UI to enable)")
        }
        None => warn!(
            preference = %hardware_preference,
            "No usable hardware acceleration device found; software transcoding will be used"
        ),
    }
    match transcode_manager.cleanup_orphaned_hls().await {
        Ok(removed) if removed > 0 => info!("Removed {removed} orphaned HLS output directories"),
        Ok(_) => {}
        Err(error) => warn!("Cannot clean orphaned HLS outputs: {error}"),
    }

    let clouddrive_config = settings
        .get(emby_clouddrive::CLOUDDRIVE_SETTING_KEY)
        .map(|raw| emby_clouddrive::CloudDriveConfig::from_json_str(raw))
        .unwrap_or_default();
    let clouddrive_service = emby_clouddrive::CloudDriveService::new(clouddrive_config);

    // 9. Build ApiState & single shared ScrobbleState (shared across API,
    // real-time dispatcher, and scheduled sync tasks).
    let scrobble_state = Arc::new(emby_app::scrobble::ScrobbleState::new());
    if let Err(error) = scrobble_state.reload(&app_state).await {
        warn!(%error, "Failed to load initial scrobble account cache");
    }
    let playback_reporting_config = settings
        .get(emby_core::playback_reporting::PLAYBACK_REPORTING_SETTING_KEY)
        .map(|raw| emby_core::playback_reporting::PlaybackReportingConfig::from_json_str(raw))
        .unwrap_or_default();
    let playback_reporting_state = Arc::new(
        emby_app::playback_reporting::PlaybackReportingState::new(playback_reporting_config),
    );
    let (server_control_tx, server_control_rx) = watch::channel(ServerControl::None);
    let api_state = ApiState::new(app_state.clone(), Arc::clone(&transcode_manager))
        .with_server_control(server_control_tx)
        .with_log_filter(log_filter)
        .with_library_scan_sender(library_scan_tx)
        .with_clouddrive(Arc::clone(&clouddrive_service))
        .with_scrobble(Arc::clone(&scrobble_state))
        .with_playback_reporting(Arc::clone(&playback_reporting_state));
    initialize_direct_link(
        &api_state.direct_link,
        settings_loaded,
        settings.get(DIRECT_LINK_SETTING_KEY).map(String::as_str),
    );
    initialize_posterizarr(
        &api_state,
        settings_loaded,
        settings
            .get(emby_app::posterizarr::POSTERIZARR_SETTING_KEY)
            .map(String::as_str),
    )
    .await;
    let image_render_concurrency = settings
        .get("image_render_concurrency")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=MAX_IMAGE_RENDER_CONCURRENCY).contains(value))
        .unwrap_or_else(default_image_render_concurrency);
    let item_dto_concurrency = settings
        .get("item_dto_concurrency")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=MAX_ITEM_DTO_CONCURRENCY).contains(value))
        .unwrap_or_else(default_item_dto_concurrency);
    let password_verification_concurrency = settings
        .get("password_verification_concurrency")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=MAX_PASSWORD_VERIFICATION_CONCURRENCY).contains(value))
        .unwrap_or_else(default_password_verification_concurrency);
    api_state.set_image_render_concurrency(image_render_concurrency);
    api_state.set_item_dto_concurrency(item_dto_concurrency);
    api_state.set_password_verification_concurrency(password_verification_concurrency);
    info!(
        item_detail_cache_limit,
        image_render_concurrency,
        item_dto_concurrency,
        password_verification_concurrency,
        "Configured runtime concurrency and cache limits"
    );

    // Backfill Chinese pinyin search tokens & A–Z sort keys for pre-existing rows
    // in the background so server startup stays non-blocking.
    {
        let pool_for_search = pool.clone();
        let state_for_search = app_state.clone();
        tokio::spawn(async move {
            match emby_db::repo::search_index::backfill_search_indexes(&pool_for_search, false)
                .await
            {
                Ok(stats)
                    if stats.entities_updated > 0
                        || stats.people_updated > 0
                        || stats.collections_updated > 0 =>
                {
                    info!(
                        entities = stats.entities_updated,
                        people = stats.people_updated,
                        collections = stats.collections_updated,
                        "Backfilled Chinese pinyin search and sort indexes"
                    );
                    state_for_search.invalidate_media_read_cache().await;
                }
                Ok(_) => {}
                Err(error) => {
                    warn!("Failed to backfill Chinese search indexes: {error}");
                }
            }
        });
    }

    // 10. Hydrate RuntimeConfig from persisted database settings
    {
        load_runtime_config(&app_state, &settings, settings_loaded, hardware_preference).await;
        if let Some(level) = configured_log_level
            && let Err(error) = api_state.set_log_level(&level)
        {
            warn!(%error, "Ignoring invalid persisted log level");
        }
        if let Some(log_retention_days) = log_retention_days {
            let log_dir_for_prune = log_dir.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                prune_rolled_logs(&log_dir_for_prune, log_retention_days)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())))
            {
                warn!(%error, "Cannot prune rolled log files");
            }
        }
    }

    // 10. Start background workers with a shared shutdown channel so in-memory
    // batching workers can flush pending writes cleanly before process exit.
    let (worker_shutdown_tx, worker_shutdown_rx) = watch::channel(false);
    let mount_protection = Arc::new(std::sync::Mutex::new(
        mount_guard::MountProtectionState::with_settings_loaded(settings_loaded),
    ));
    let (deleted_media_handle, scan_dispatcher_handle) = start_fs_watcher(
        fs_event_rx,
        library_scan_rx,
        app_state.clone(),
        Arc::clone(&scrobble_state),
        Arc::clone(&mount_protection),
        worker_shutdown_rx.clone(),
    )
    .await;
    let (scheduler_shutdown_tx, scheduler_shutdown_rx) = watch::channel(false);
    let scheduler = start_scheduled_task_runner(app_state.clone(), scheduler_shutdown_rx);
    start_log_retention_worker(pool.clone(), log_dir.clone(), worker_shutdown_rx.clone());
    let _rendered_image_cache_handle = start_rendered_image_cache_retention_worker(
        config.cache_dir.clone(),
        worker_shutdown_rx.clone(),
    );
    let _orphaned_image_cache_handle = start_orphaned_image_cache_retention_worker(
        pool.clone(),
        config.cache_dir.clone(),
        worker_shutdown_rx.clone(),
    );
    let _daily_maintenance_handle = start_daily_maintenance_worker(
        pool.clone(),
        config.cache_dir.clone(),
        worker_shutdown_rx.clone(),
    );
    let _discovery_handle =
        discovery::start_lan_discovery(app_state.clone(), worker_shutdown_rx.clone()).await;
    let _clouddrive_bridge_handle = clouddrive_bridge::start_clouddrive_bridge(
        app_state.clone(),
        Arc::clone(&clouddrive_service),
        mount_protection,
        worker_shutdown_rx.clone(),
    );

    // 11. Start activity & playback progress updaters (flushed on graceful shutdown)
    let activity_handle =
        start_activity_updater(activity_rx, pool.clone(), worker_shutdown_rx.clone());
    let progress_handle = start_playback_progress_updater(
        playback_progress_rx,
        app_state.clone(),
        worker_shutdown_rx.clone(),
    );
    let webhook_handle = Arc::clone(&api_state.webhooks).spawn_dispatcher(
        app_state.clone(),
        webhook_rx,
        worker_shutdown_rx.clone(),
    );
    let scrobble_handle = emby_app::scrobble::start_scrobble_dispatcher(
        app_state.clone(),
        Arc::clone(&scrobble_state),
        scrobble_rx,
        worker_shutdown_rx.clone(),
    );
    let playback_reporting_handle = emby_app::playback_reporting::start_playback_reporting_worker(
        pool.clone(),
        Arc::clone(&playback_reporting_state),
        playback_reporting_queue,
        worker_shutdown_rx.clone(),
    );
    let poster_dispatch = tokio::spawn(emby_app::posterizarr::dispatcher::run(
        app_state.clone(),
        api_state.posterizarr.clone(),
        poster_rx,
        worker_shutdown_rx.clone(),
    ));
    let poster_sync = tokio::spawn(emby_app::posterizarr::ws_sync::run(
        app_state.clone(),
        api_state.posterizarr.clone(),
        worker_shutdown_rx.clone(),
    ));
    let scrape_resume = tokio::spawn(metadata_resume::metadata_scrape_resume_worker(
        app_state.clone(),
        worker_shutdown_rx.clone(),
    ));
    let flush_handles = [
        ("metadata_scrape_resume_worker", scrape_resume),
        ("deleted_media_refresher", deleted_media_handle),
        ("library_scan_dispatcher", scan_dispatcher_handle),
        ("activity_updater", activity_handle),
        ("playback_progress_updater", progress_handle),
        ("webhook_dispatcher", webhook_handle),
        ("posterizarr_dispatcher", poster_dispatch),
        ("posterizarr_sync", poster_sync),
        ("scrobble_dispatcher", scrobble_handle),
        ("playback_reporting_worker", playback_reporting_handle),
    ];

    // 12. 定期维护 sessions：
    //   - 存在活跃播放（或刚结束/启动首轮）时每 60 秒清理残留的 now-playing 状态（2 分钟无心跳）
    //   - 完全空闲时跳过 60 秒查库，每 15 分钟统一执行 now-playing 兜底、24 小时非活跃超时及 30 天清理
    spawn_session_maintenance_worker(
        pool.clone(),
        app_state.clone(),
        api_state.clone(),
        worker_shutdown_rx.clone(),
    );

    // 11. Build HTTP service (with pre-routing Emby path canonicalization)
    let service = build_service(api_state.clone());

    // 12. Start HTTP servers
    let configured_addr = format!("{}:{}", config.server_host, config.server_port);
    let addr: SocketAddr = match configured_addr.parse() {
        Ok(address) => address,
        Err(error) => {
            error!("FATAL: Invalid server address {configured_addr:?}: {error}");
            std::process::exit(1);
        }
    };

    info!("Listening on http://{addr}");

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("FATAL: Cannot bind to {addr}: {e}");
            std::process::exit(1);
        }
    };
    app_state.emit_webhook(emby_core::webhook::WebhookEvent::SystemStartup);

    // Drain HTTP, signal persistent jobs and cancel FFmpeg concurrently. A streaming
    // response may hold an Axum connection open until its child exits.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let control = server_control_rx.clone();
    let server = axum::serve(
        listener,
        service.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal(control).await;
        let _ = shutdown_tx.send(());
    });
    let (result, ()) = tokio::join!(async { server.await }, async {
        let _ = shutdown_rx.await;
        let _ = scheduler_shutdown_tx.send(true);
        app_state.cancel_all_jobs(CancelReason::ServerShutdown);
        transcode_manager.shutdown_all().await;
    });
    if let Err(error) = result {
        error!("Server error: {error}");
    }

    drain_jobs_and_flush_workers(&app_state, scheduler, worker_shutdown_tx, flush_handles).await;

    match *server_control_rx.borrow() {
        ServerControl::Restart => {
            info!("Restart requested through System/Restart");
            if let Err(error) = restart_current_process() {
                error!("Cannot restart server process: {error}");
            }
        }
        ServerControl::Shutdown => info!("Server stopped through System/Shutdown"),
        ServerControl::None => info!("Server stopped"),
    }
}

fn spawn_session_maintenance_worker(
    clean_pool: emby_db::PgPool,
    clean_state: AppState,
    clean_api_state: ApiState,
    mut session_shutdown_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tick_count: u64 = 0;
        let mut had_active_or_stale_playback = true;
        loop {
            tokio::select! {
                _ = wait_for_shutdown(&mut session_shutdown_rx) => break,
                _ = interval.tick() => {}
            }
            let is_full_maintenance_tick = tick_count.is_multiple_of(15);
            let has_active_playback = clean_api_state.has_active_playback();
            if is_full_maintenance_tick || has_active_playback || had_active_or_stale_playback {
                let playback_cutoff = chrono::Utc::now() - chrono::Duration::minutes(2);
                match emby_db::repo::sessions::clear_stale_now_playing(&clean_pool, playback_cutoff)
                    .await
                {
                    Ok(cleared_count) => {
                        if cleared_count > 0 {
                            info!("Cleared {cleared_count} stale now-playing sessions");
                        }
                        had_active_or_stale_playback = has_active_playback || cleared_count > 0;
                    }
                    Err(e) => {
                        warn!("Now-playing cleanup failed: {e}");
                        had_active_or_stale_playback = true;
                    }
                }
            }
            if is_full_maintenance_tick {
                // 超时：活跃 session 超过 24 小时未活跃 → 标记为非活跃并驱逐内存/WS 缓存
                let timeout_cutoff = chrono::Utc::now() - chrono::Duration::hours(24);
                match emby_db::repo::sessions::timeout_inactive(&clean_pool, timeout_cutoff).await {
                    Ok(ids) if !ids.is_empty() => {
                        let n = ids.len();
                        clean_state.evict_cached_sessions_by_ids(&ids).await;
                        info!("Timed out {n} inactive sessions");
                    }
                    Err(e) => warn!("Session timeout failed: {e}"),
                    _ => {}
                }
                // 清理：非活跃 session 超过 30 天 → 物理删除
                let delete_cutoff = chrono::Utc::now() - chrono::Duration::days(30);
                match emby_db::repo::sessions::delete_old(&clean_pool, delete_cutoff).await {
                    Ok(n) if n > 0 => info!("Deleted {n} old sessions"),
                    Err(e) => warn!("Session cleanup failed: {e}"),
                    _ => {}
                }
            }
            tick_count = tick_count.wrapping_add(1);
        }
    });
}

const ACTIVE_JOB_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const WORKER_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

async fn drain_jobs_and_flush_workers(
    state: &AppState,
    mut scheduler: tokio::task::JoinHandle<()>,
    worker_shutdown_tx: watch::Sender<bool>,
    flush_handles: impl IntoIterator<Item = (&'static str, tokio::task::JoinHandle<()>)>,
) {
    let started = tokio::time::Instant::now();
    let deadline = started + ACTIVE_JOB_SHUTDOWN_TIMEOUT;
    // Settle existing claims immediately, then catch any batch already being claimed.
    cancel_queued_scheduled_tasks(state);
    match tokio::time::timeout_at(deadline, &mut scheduler).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(%error, "Scheduled task runner ended with an error"),
        Err(_) => {
            scheduler.abort();
            warn!("Timed out stopping the scheduled task runner");
        }
    }
    cancel_queued_scheduled_tasks(state);
    let remaining = ACTIVE_JOB_SHUTDOWN_TIMEOUT.saturating_sub(started.elapsed());
    if !state.wait_for_active_jobs(remaining).await {
        warn!(
            timeout_secs = ACTIVE_JOB_SHUTDOWN_TIMEOUT.as_secs(),
            "Timed out waiting for active jobs to persist terminal state during shutdown"
        );
    }

    // Keep consumers alive for final webhooks and activity, reserving at least
    // two seconds for their flush even when a producer stalls.
    let _ = worker_shutdown_tx.send(true);
    let flush_budget =
        WORKER_SHUTDOWN_FLUSH_TIMEOUT - started.elapsed().min(ACTIVE_JOB_SHUTDOWN_TIMEOUT);
    let flush_workers = async {
        let tasks = flush_handles.into_iter().map(|(worker, handle)| async move {
            if let Err(error) = handle.await {
                warn!(worker, %error, "Background worker ended with error during shutdown flush");
            }
        });
        futures_util::future::join_all(tasks).await;
    };
    if tokio::time::timeout(flush_budget, flush_workers)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = flush_budget.as_secs_f64(),
            "Timed out waiting for background workers to flush pending state during shutdown"
        );
    }
}

#[derive(Clone)]
struct RedactingMakeWriter<M> {
    inner: M,
}

impl<M> RedactingMakeWriter<M> {
    fn new(inner: M) -> Self {
        Self { inner }
    }
}

impl<'a, M: tracing_subscriber::fmt::MakeWriter<'a>> tracing_subscriber::fmt::MakeWriter<'a>
    for RedactingMakeWriter<M>
{
    type Writer = RedactingLineWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingLineWriter::new(self.inner.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingLineWriter::new(self.inner.make_writer_for(meta))
    }
}

#[derive(Clone)]
struct BroadcastMakeWriter {
    tx: Arc<broadcast::Sender<String>>,
}

const MAX_BROADCAST_LINE_BYTES: usize = 64 * 1024;

struct BroadcastLineWriter {
    tx: Arc<broadcast::Sender<String>>,
    buf: Vec<u8>,
    truncated: bool,
}

impl std::io::Write for BroadcastLineWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.truncated && self.tx.receiver_count() > 0 {
            let remaining = MAX_BROADCAST_LINE_BYTES - self.buf.len();
            self.buf.extend_from_slice(&buf[..buf.len().min(remaining)]);
            if buf.len() > remaining {
                const MARKER: &[u8] = b" ... [truncated]";
                let end = MAX_BROADCAST_LINE_BYTES - MARKER.len();
                let boundary = std::str::from_utf8(&self.buf[..end])
                    .map_or_else(|error| error.valid_up_to(), str::len);
                self.buf.truncate(boundary);
                self.buf.extend_from_slice(MARKER);
                self.truncated = true;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for BroadcastLineWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() && self.tx.receiver_count() > 0 {
            let text = String::from_utf8_lossy(&self.buf);
            for line in text.lines() {
                if !line.is_empty() {
                    let _ = self.tx.send(line.to_owned());
                }
            }
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BroadcastMakeWriter {
    type Writer = BroadcastLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        BroadcastLineWriter {
            tx: Arc::clone(&self.tx),
            buf: Vec::new(),
            truncated: false,
        }
    }
}

fn init_tracing(
    log_dir: &std::path::Path,
) -> (
    reload::Handle<EnvFilter, Registry>,
    Arc<broadcast::Sender<String>>,
    [WorkerGuard; 2],
) {
    // runtime-guard: allow-blocking(boot-log-directory)
    if let Err(error) = std::fs::create_dir_all(log_dir) {
        eprintln!(
            "WARN: Cannot create log directory {}: {error}",
            log_dir.display()
        );
    }
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let (filter_layer, filter_handle) = reload::Layer::new(env_filter);
    let file_appender = rolling::daily(log_dir, "linlangserver.log");
    let (stdout_writer, stdout_guard) = tracing_appender::non_blocking(std::io::stdout());
    let (file_writer, file_guard) = tracing_appender::non_blocking(file_appender);
    let (log_broadcast_tx, _) = broadcast::channel::<String>(512);
    let log_broadcast_tx = Arc::new(log_broadcast_tx);

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_timer(LocalTime::rfc_3339())
                .with_writer(RedactingMakeWriter::new(stdout_writer)),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_timer(LocalTime::rfc_3339())
                .with_writer(RedactingMakeWriter::new(file_writer)),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_timer(LocalTime::rfc_3339())
                .with_writer(RedactingMakeWriter::new(BroadcastMakeWriter {
                    tx: Arc::clone(&log_broadcast_tx),
                })),
        )
        .init();

    // Both non-blocking writers require their guards to remain alive until
    // shutdown, otherwise their worker threads stop and queued events vanish.
    (filter_handle, log_broadcast_tx, [stdout_guard, file_guard])
}

fn verify_ffmpeg(ffmpeg_path: &PathBuf) {
    // runtime-guard: allow-blocking(boot-ffmpeg-version)
    match std::process::Command::new(ffmpeg_path)
        .arg("-version")
        .output()
    {
        Ok(output) if output.status.success() => {
            let version_line = String::from_utf8_lossy(&output.stdout);
            let version = version_line.lines().next().unwrap_or("unknown");
            info!("FFmpeg found: {version}");
        }
        Ok(_) => {
            warn!("FFmpeg found but returned non-zero exit code");
        }
        Err(e) => {
            warn!(
                "FFmpeg not found at {}: {e}. Transcoding will be unavailable.",
                ffmpeg_path.display()
            );
        }
    }
}

/// Create required data directories.
async fn create_dirs(config: &AppConfig) -> std::io::Result<()> {
    for dir in [
        &config.transcode_dir,
        &config.cache_dir,
        &config.config_dir,
        &config.data_dir,
    ] {
        tokio::fs::create_dir_all(dir).await?;
    }
    Ok(())
}

/// Wait for shutdown signal (Ctrl+C, SIGTERM, or an authenticated API command).
async fn shutdown_signal(mut server_control_rx: watch::Receiver<ServerControl>) {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            error!(%error, "Failed to install Ctrl+C handler");
            return "Shutting down after Ctrl+C handler failure";
        }
        "Received Ctrl+C, shutting down..."
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
                "Received SIGTERM, shutting down..."
            }
            Err(error) => {
                error!(%error, "Failed to install SIGTERM handler");
                "Shutting down after SIGTERM handler failure"
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<&str>();

    let message = tokio::select! {
        message = ctrl_c => message,
        message = terminate => message,
        changed = server_control_rx.changed() => {
            if changed.is_err() {
                return;
            }
            match *server_control_rx.borrow() {
                ServerControl::Restart => "Received restart request, shutting down gracefully...",
                ServerControl::Shutdown => "Received shutdown request, shutting down gracefully...",
                ServerControl::None => return,
            }
        }
    };
    info!("{message}");
}

/// Replaces the server process after the listener has been released.
///
/// Unix `exec` keeps the PID and inherited environment, which works for a
/// foreground binary, Docker, launchd, and systemd without a supervisor-only
/// restart convention. The non-Unix fallback starts the same binary after the
/// listener is gone and then lets the current process exit normally.
#[cfg(unix)]
fn restart_current_process() -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe()?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // runtime-guard: allow-blocking(main-thread-restart-after-shutdown)
    let error = std::process::Command::new(executable).args(args).exec();
    Err(error)
}

#[cfg(not(unix))]
fn restart_current_process() -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // runtime-guard: allow-blocking(main-thread-restart-after-shutdown)
    std::process::Command::new(executable).args(args).spawn()?;
    Ok(())
}
