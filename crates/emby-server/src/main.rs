//! Linger server entry point.
//!
//! Startup sequence:
//! 1. Load configuration from environment
//! 2. Initialize tracing/logging
//! 3. Connect to PostgreSQL and run migrations
//! 4. Verify external dependencies (FFmpeg)
//! 5. Build AppState and ApiState
//! 6. Start FS watcher background task
//! 7. Start axum HTTP server with graceful shutdown

mod discovery;
mod media_parser;
mod metadata_queue;
mod mount_guard;
mod scanner_service;
mod workers;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use emby_api::router::build_service;
use emby_api::state::{ApiState, LibraryScanRequest, ServerControl};
use emby_core::{
    cache::RedisCache,
    config::AppConfig,
    linger_build_revision, linger_version,
    state::{AppState, FsEvent, non_empty_config_value},
};
use emby_db::pool::{create_pool, run_migrations};
use emby_media::hardware::{HardwareAcceleration, HardwareAccelerationCapabilities};
use emby_media::process::configure_media_process;
use emby_media::transcode::TranscodeManager;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};
use tracing_appender::{non_blocking::WorkerGuard, rolling};
use tracing_subscriber::{
    EnvFilter, Registry, fmt::time::LocalTime, layer::SubscriberExt, reload,
    util::SubscriberInitExt,
};

use crate::scanner_service::start_fs_watcher;
use crate::workers::{
    prune_rolled_logs, resolve_log_retention_days, start_activity_updater,
    start_log_retention_worker, start_orphaned_image_cache_retention_worker,
    start_playback_progress_updater, start_rendered_image_cache_retention_worker,
    start_scheduled_task_runner, wait_for_shutdown,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod intro_detection;
mod video_previews;

#[tokio::main]
async fn main() {
    // 1. Load configuration
    let config = match AppConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FATAL: Failed to load configuration: {e}");
            std::process::exit(1);
        }
    };

    // 2. Initialize tracing
    let log_dir = config.data_dir.join("logs");
    let (log_filter, _log_guards) = init_tracing(&log_dir);

    info!(
        "Starting Linger {} ({})",
        linger_version(),
        linger_build_revision()
    );
    info!("Server: {} ({})", config.server_name, config.server_id);
    info!(
        probe_concurrency = config.probe_semaphore_limit,
        background_work_budget = config.background_work_budget,
        "Media probe and background work concurrency configured"
    );

    // 3. Connect to PostgreSQL
    info!("Connecting to PostgreSQL...");
    let pool = match create_pool(&config.database_url, config.database_max_connections).await {
        Ok(p) => {
            info!(
                max_connections = config.database_max_connections,
                "Database connection pool established"
            );
            p
        }
        Err(e) => {
            error!("FATAL: Cannot connect to database: {e}");
            std::process::exit(1);
        }
    };

    // 4. Run migrations
    info!("Running database migrations...");
    if let Err(e) = run_migrations(&pool).await {
        error!("FATAL: Database migration failed: {e}");
        std::process::exit(1);
    }
    info!("Database migrations complete");
    match emby_db::repo::import_jobs::fail_interrupted(&pool).await {
        Ok(count) if count > 0 => warn!(count, "Marked interrupted Emby import jobs as failed"),
        Ok(_) => {}
        Err(error) => {
            error!("FATAL: Cannot recover interrupted Emby import jobs: {error}");
            std::process::exit(1);
        }
    }
    match emby_db::repo::people::backfill_people_from_entity_credits(&pool).await {
        Ok(inserted) if inserted > 0 => info!(inserted, "Backfilled missing canonical people"),
        Ok(_) => {}
        Err(error) => {
            error!("FATAL: Cannot backfill canonical people: {error}");
            std::process::exit(1);
        }
    }
    match emby_db::repo::people::backfill_public_ids(&pool).await {
        Ok(updated) if updated > 0 => info!(updated, "Backfilled public person IDs"),
        Ok(_) => {}
        Err(error) => {
            error!("FATAL: Cannot backfill public person IDs: {error}");
            std::process::exit(1);
        }
    }

    // 5. Verify FFmpeg
    verify_ffmpeg(&config.ffmpeg_path);

    // 6. Create required directories
    if let Err(error) = create_dirs(&config).await {
        error!("FATAL: Cannot create required data directories: {error}");
        std::process::exit(1);
    }
    // 7. Build AppState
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
    let (fs_event_tx, fs_event_rx) =
        mpsc::channel::<FsEvent>(config.fs_watcher_channel_buffer.max(1));
    let (library_scan_tx, library_scan_rx) = mpsc::channel::<LibraryScanRequest>(8);
    let (app_state, activity_rx, playback_progress_rx) = AppState::new(
        pool.clone(),
        config.clone(),
        fs_event_tx.clone(),
        redis_cache,
    );

    // 8. Build TranscodeManager. The administrator UI may persist a safer
    // per-server limit than the compose default; invalid stored values fall
    // back to the environment configuration.
    let saved_max_transcodes =
        match emby_db::repo::settings::get(&pool, "max_concurrent_transcodes").await {
            Ok(value) => value,
            Err(error) => {
                warn!(
                    %error,
                    "Failed to load max_concurrent_transcodes setting; using configured default"
                );
                None
            }
        };
    let max_concurrent_transcodes = saved_max_transcodes
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| (1..=64).contains(value))
        .unwrap_or(config.max_concurrent_transcodes.clamp(1, 64));
    info!(max_concurrent_transcodes, "Configured transcode capacity");
    let transcode_manager = Arc::new(TranscodeManager::with_max_concurrent(
        config.ffmpeg_path.clone(),
        config.transcode_dir.clone(),
        max_concurrent_transcodes,
    ));
    let hardware_acceleration =
        detect_hardware_acceleration(&config.ffmpeg_path, &config.hardware_acceleration).await;
    transcode_manager
        .set_hardware_acceleration(hardware_acceleration.clone())
        .await;
    match hardware_acceleration {
        Some(ref capabilities) => info!(
            backend = capabilities.backend.as_str(),
            codecs = ?capabilities.video_codecs,
            "Hardware transcoding enabled"
        ),
        None if config.hardware_acceleration == "none" => {
            info!("Hardware transcoding disabled by HARDWARE_ACCELERATION=none")
        }
        None => warn!(
            preference = %config.hardware_acceleration,
            "No usable hardware acceleration device found; software transcoding will be used"
        ),
    }
    match transcode_manager.cleanup_orphaned_hls().await {
        Ok(removed) if removed > 0 => info!("Removed {removed} orphaned HLS output directories"),
        Ok(_) => {}
        Err(error) => warn!("Cannot clean orphaned HLS outputs: {error}"),
    }

    // 9. Build ApiState
    let (server_control_tx, server_control_rx) = watch::channel(ServerControl::None);
    let api_state = ApiState::new(app_state.clone(), Arc::clone(&transcode_manager))
        .with_server_control(server_control_tx)
        .with_log_filter(log_filter)
        .with_library_scan_sender(library_scan_tx);

    // 10. Load mutable user overrides from the database. Application provider
    // credentials stay in AppConfig and are resolved only when no override exists.
    {
        let (settings, settings_loaded) = match emby_db::repo::settings::get_all(&pool).await {
            Ok(settings) => (settings, true),
            Err(error) => {
                warn!("Cannot load persisted runtime settings: {error}");
                (std::collections::HashMap::new(), false)
            }
        };
        let configured_log_level = settings.get("log_level").cloned();
        let log_retention_days = if settings_loaded {
            resolve_log_retention_days(Ok::<_, std::convert::Infallible>(
                settings.get("log_file_retention_days").cloned(),
            ))
        } else {
            warn!("Skipping startup log pruning because persisted settings could not be loaded");
            None
        };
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
        if let Some(v) = settings.get("http_proxy") {
            if !v.is_empty() {
                rt.http_proxy = Some(v.clone());
            }
        }
        if rt.opensubtitles_api_key.is_none() {
            rt.opensubtitles_api_key =
                non_empty_config_value(app_state.config.opensubtitles_api_key.clone());
        }
        if rt.opensubtitles_username.is_none() {
            rt.opensubtitles_username =
                non_empty_config_value(app_state.config.opensubtitles_username.clone());
        }
        if rt.opensubtitles_password.is_none() {
            rt.opensubtitles_password =
                non_empty_config_value(app_state.config.opensubtitles_password.clone());
        }
        info!(
            "Runtime config loaded: tmdb_key={}, tvdb_key={}, fanart_key={}, opensubtitles_key={}, proxy={}",
            if rt.tmdb_api_key.is_some()
                || non_empty_config_value(app_state.config.tmdb_api_key.clone()).is_some()
            {
                "set"
            } else {
                "not set"
            },
            if rt.tvdb_api_key.is_some()
                || non_empty_config_value(app_state.config.tvdb_api_key.clone()).is_some()
            {
                "set"
            } else {
                "not set"
            },
            if rt.fanart_api_key.is_some()
                || non_empty_config_value(app_state.config.fanart_api_key.clone()).is_some()
            {
                "set"
            } else {
                "not set"
            },
            if rt.opensubtitles_api_key.is_some() {
                "set"
            } else {
                "not set"
            },
            rt.http_proxy.as_deref().unwrap_or("none")
        );
        drop(rt);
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
    let deleted_media_handle = start_fs_watcher(
        fs_event_rx,
        library_scan_rx,
        app_state.clone(),
        &config,
        worker_shutdown_rx.clone(),
    )
    .await;
    start_scheduled_task_runner(app_state.clone(), worker_shutdown_rx.clone());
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
    let _discovery_handle =
        discovery::start_lan_discovery(app_state.clone(), worker_shutdown_rx.clone()).await;

    // 11. Start activity & playback progress updaters (flushed on graceful shutdown)
    let activity_handle =
        start_activity_updater(activity_rx, pool.clone(), worker_shutdown_rx.clone());
    let progress_handle = start_playback_progress_updater(
        playback_progress_rx,
        app_state.clone(),
        worker_shutdown_rx.clone(),
    );
    let flush_handles = [
        ("deleted_media_refresher", deleted_media_handle),
        ("activity_updater", activity_handle),
        ("playback_progress_updater", progress_handle),
    ];

    // 12. 定期维护 sessions：
    //   - 每 60 秒清理残留的 now-playing 状态（2 分钟无心跳）
    //   - 每 15 分钟将超过 24 小时未活跃的 session 标为非活跃，并物理删除超过 30 天的非活跃 session
    {
        let clean_pool = pool.clone();
        let mut session_shutdown_rx = worker_shutdown_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick_count: u64 = 0;
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut session_shutdown_rx) => break,
                    _ = interval.tick() => {}
                }
                let playback_cutoff = chrono::Utc::now() - chrono::Duration::minutes(2);
                match emby_db::repo::sessions::clear_stale_now_playing(&clean_pool, playback_cutoff)
                    .await
                {
                    Ok(n) if n > 0 => info!("Cleared {n} stale now-playing sessions"),
                    Err(e) => warn!("Now-playing cleanup failed: {e}"),
                    _ => {}
                }
                if tick_count % 15 == 0 {
                    // 超时：活跃 session 超过 24 小时未活跃 → 标记为非活跃
                    let timeout_cutoff = chrono::Utc::now() - chrono::Duration::hours(24);
                    match emby_db::repo::sessions::timeout_inactive(&clean_pool, timeout_cutoff)
                        .await
                    {
                        Ok(n) if n > 0 => info!("Timed out {n} inactive sessions"),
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

    // Graceful shutdown on Ctrl+C, SIGTERM, or an authenticated system command.
    axum::serve(
        listener,
        service.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(server_control_rx.clone()))
    .await
    .unwrap_or_else(|e| error!("Server error: {e}"));

    // Signal background workers to stop and flush buffered session activity,
    // playback progress, and deleted-media updates before exiting.
    let _ = worker_shutdown_tx.send(true);
    const WORKER_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
    let flush_workers = async {
        for (worker, handle) in flush_handles {
            if let Err(error) = handle.await {
                warn!(worker, %error, "Background worker ended with error during shutdown flush");
            }
        }
    };
    if tokio::time::timeout(WORKER_SHUTDOWN_FLUSH_TIMEOUT, flush_workers)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = WORKER_SHUTDOWN_FLUSH_TIMEOUT.as_secs(),
            "Timed out waiting for background workers to flush pending state during shutdown"
        );
    }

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

fn init_tracing(
    log_dir: &std::path::Path,
) -> (reload::Handle<EnvFilter, Registry>, [WorkerGuard; 2]) {
    if let Err(error) = std::fs::create_dir_all(log_dir) {
        eprintln!(
            "WARN: Cannot create log directory {}: {error}",
            log_dir.display()
        );
    }
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let (filter_layer, filter_handle) = reload::Layer::new(env_filter);
    let file_appender = rolling::daily(log_dir, "lingerserver.log");
    let (stdout_writer, stdout_guard) = tracing_appender::non_blocking(std::io::stdout());
    let (file_writer, file_guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_timer(LocalTime::rfc_3339())
                .with_writer(stdout_writer),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(false)
                .with_timer(LocalTime::rfc_3339())
                .with_writer(file_writer),
        )
        .init();

    // Both non-blocking writers require their guards to remain alive until
    // shutdown, otherwise their worker threads stop and queued events vanish.
    (filter_handle, [stdout_guard, file_guard])
}

/// Verify FFmpeg is available and print version.
/// Probe each supported accelerator once with an actual one-frame encode.
/// Merely listing an FFmpeg encoder is insufficient: a container may include
/// the binary but lack `/dev/dri`, an NVIDIA runtime, or a matching driver.
async fn detect_hardware_acceleration(
    ffmpeg_path: &Path,
    preference: &str,
) -> Option<HardwareAccelerationCapabilities> {
    if preference == "none" {
        return None;
    }

    let candidates: &[HardwareAcceleration] = if cfg!(target_os = "macos") {
        &[HardwareAcceleration::VideoToolbox]
    } else {
        // Prefer the discrete NVIDIA path when it is available. Intel QSV is
        // next, then VAAPI which covers Intel and AMD on Linux.
        &[
            HardwareAcceleration::Nvenc,
            HardwareAcceleration::Qsv,
            HardwareAcceleration::Vaapi,
        ]
    };

    for backend in candidates {
        if preference != "auto" && preference != backend.as_str() {
            continue;
        }
        if matches!(
            backend,
            HardwareAcceleration::Vaapi | HardwareAcceleration::Qsv
        ) && !Path::new("/dev/dri/renderD128").exists()
        {
            continue;
        }
        let mut video_codecs = Vec::new();
        for codec in ["h264", "hevc", "av1"] {
            if backend.encoder_for(codec).is_some()
                && hardware_encode_self_test(ffmpeg_path, *backend, codec).await
            {
                video_codecs.push(codec.to_owned());
            }
        }
        if !video_codecs.is_empty() {
            return Some(HardwareAccelerationCapabilities {
                backend: *backend,
                video_codecs,
            });
        }
    }
    None
}

async fn hardware_encode_self_test(
    ffmpeg_path: &Path,
    backend: HardwareAcceleration,
    codec: &str,
) -> bool {
    let Some(encoder) = backend.encoder_for(codec) else {
        return false;
    };
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:r=1",
        "-frames:v",
        "1",
    ];
    match backend {
        HardwareAcceleration::Nvenc => args.extend(["-c:v", encoder]),
        HardwareAcceleration::Vaapi => args.extend([
            "-vaapi_device",
            "/dev/dri/renderD128",
            "-vf",
            "format=nv12,hwupload,scale_vaapi=format=nv12",
            "-c:v",
            encoder,
        ]),
        HardwareAcceleration::Qsv => args.extend([
            "-qsv_device",
            "/dev/dri/renderD128",
            "-vf",
            "format=nv12,hwupload=extra_hw_frames=16",
            "-c:v",
            encoder,
        ]),
        HardwareAcceleration::VideoToolbox => args.extend(["-c:v", encoder]),
    }
    args.extend(["-f", "null", "-"]);

    let mut command = tokio::process::Command::new(ffmpeg_path);
    configure_media_process(command.args(args).kill_on_drop(true), &[]);
    match tokio::time::timeout(Duration::from_secs(8), command.output()).await {
        Ok(Ok(output)) if output.status.success() => true,
        Ok(Ok(output)) => {
            debug!(
                backend = backend.as_str(), codec,
                stderr = %String::from_utf8_lossy(&output.stderr),
                "Hardware acceleration self-test unavailable"
            );
            false
        }
        Ok(Err(error)) => {
            debug!(backend = backend.as_str(), codec, %error, "Cannot start hardware acceleration self-test");
            false
        }
        Err(_) => {
            debug!(
                backend = backend.as_str(),
                codec, "Hardware acceleration self-test timed out"
            );
            false
        }
    }
}

fn verify_ffmpeg(ffmpeg_path: &PathBuf) {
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
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => { info!("Received Ctrl+C, shutting down..."); }
        _ = terminate => { info!("Received SIGTERM, shutting down..."); }
        changed = server_control_rx.changed() => {
            if changed.is_ok() {
                match *server_control_rx.borrow() {
                    ServerControl::Restart => info!("Received restart request, shutting down gracefully..."),
                    ServerControl::Shutdown => info!("Received shutdown request, shutting down gracefully..."),
                    ServerControl::None => {}
                }
            }
        }
    }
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
    let error = std::process::Command::new(executable).args(args).exec();
    Err(error)
}

#[cfg(not(unix))]
fn restart_current_process() -> std::io::Result<()> {
    let executable = std::env::current_exe()?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    std::process::Command::new(executable).args(args).spawn()?;
    Ok(())
}
