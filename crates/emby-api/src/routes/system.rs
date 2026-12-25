//! SystemService + ConfigurationService + ScheduledTaskService route handlers.

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Extension, Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_core::{
    config::{
        DEFAULT_ITEM_DETAIL_CACHE_LIMIT, DEFAULT_MAX_CONCURRENT_TRANSCODES,
        DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT, DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS,
        DEFAULT_SERVER_NAME, MAX_CONCURRENT_TRANSCODES_LIMIT, MAX_DATABASE_MAX_CONNECTIONS,
        MAX_IMAGE_RENDER_CONCURRENCY, MAX_ITEM_DETAIL_CACHE_LIMIT, MAX_ITEM_DTO_CONCURRENCY,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY, MIN_DATABASE_MAX_CONNECTIONS,
        MIN_ITEM_DETAIL_CACHE_LIMIT, database_max_connections_env_override,
        default_image_render_concurrency, default_item_dto_concurrency,
        default_password_verification_concurrency, normalize_hardware_acceleration,
    },
    error::{AppError, AppResult},
    linlang_version,
    state::{
        PLAYBACK_TRACK_PREFERENCES_SETTING_KEY, PlaybackTrackPreferences, non_empty_config_value,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::{
    client_network_settings, is_in_endpoint_network, resolve_client_ip_with_networks,
};
use crate::routes::library::emby_date;
use crate::state::{ApiState, ServerControl, WsConnectionGuard, normalize_log_level};
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader},
    sync::RwLock,
};
use tokio_util::io::ReaderStream;

// Keep an unexpectedly noisy server from allocating one unbounded WebSocket
// message every polling interval. Remaining bytes are delivered on the next
// tick, preserving the log stream without competing with playback for memory.
const MAX_STREAMED_LOG_BATCH_BYTES: u64 = 256 * 1024;
const WAKE_ON_LAN_INFO_TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct WakeOnLanInfoSnapshot {
    refreshed_at: Option<Instant>,
    targets: Vec<Value>,
}

fn wake_on_lan_info_snapshot() -> &'static RwLock<WakeOnLanInfoSnapshot> {
    static SNAPSHOT: OnceLock<RwLock<WakeOnLanInfoSnapshot>> = OnceLock::new();
    SNAPSHOT.get_or_init(|| RwLock::new(WakeOnLanInfoSnapshot::default()))
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/System/Info", get(get_system_info))
        .route(
            "/System/Info/Public",
            get(get_public_system_info).head(get_public_system_info_head),
        )
        .route("/System/Ping", get(ping).post(ping))
        // 日志 — `/System/Logs` 返回数组，`/System/Logs/Query` 返回分页 QueryResult
        .route("/System/Logs/Query", get(query_log_files))
        .route("/System/Logs/{name}/Stream", get(stream_log_lines))
        .route("/System/Logs/{name}", get(get_log_by_name))
        .route("/System/Logs/{name}/Lines", get(get_log_lines))
        .route("/System/Logs", get(list_log_files))
        .route("/System/Logs/Log", get(get_log_compat))
        .route("/System/ActivityLog/Entries", get(get_activity_log))
        .route(
            "/System/Restart",
            post(|s, a| control_server(s, a, ServerControl::Restart)),
        )
        .route(
            "/System/Shutdown",
            post(|s, a| control_server(s, a, ServerControl::Shutdown)),
        )
        .route("/System/Endpoint", get(get_endpoint_info))
        .route("/System/WakeOnLanInfo", get(get_wol_info))
        .route(
            "/Linlang/MetadataProviders",
            get(get_metadata_provider_settings),
        )
        .route(
            "/System/Configuration",
            get(get_configuration).post(update_configuration),
        )
        .route("/System/Configuration/Partial", post(update_configuration))
        .route(
            "/System/Configuration/{key}",
            get(get_config_section).post(update_config_section),
        )
        .route("/ScheduledTasks", get(list_scheduled_tasks))
        .route("/ScheduledTasks/{id}", get(get_scheduled_task))
        .route("/ScheduledTasks/{id}/Triggers", post(update_task_triggers))
        .route(
            "/ScheduledTasks/Running/{id}",
            post(start_task).delete(stop_task),
        )
        .route("/ScheduledTasks/Running/{id}/Delete", post(stop_task))
        // 发行说明（stub）
        .route("/System/ReleaseNotes", get(get_release_notes))
        .route(
            "/System/ReleaseNotes/Versions",
            get(get_release_notes_versions),
        )
        // 媒体库可用选项
        .route(
            "/Libraries/AvailableOptions",
            get(get_available_library_options),
        )
}

fn parse_os_release_field(raw: &str, key: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let mut value = v.trim();
        if ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
            && value.len() >= 2
        {
            value = &value[1..value.len() - 1];
        }
        let unescaped = value.replace("\\\"", "\"").replace("\\\\", "\\");
        let cleaned = unescaped.trim();
        if !cleaned.is_empty() {
            return Some(cleaned.to_string());
        }
    }
    None
}

fn format_linux_os_display_name(
    os_release: Option<&str>,
    debian_version: Option<&str>,
    kernel_release: Option<&str>,
) -> String {
    let distro = os_release.and_then(|raw| {
        let mut pretty = parse_os_release_field(raw, "PRETTY_NAME").or_else(|| {
            let name = parse_os_release_field(raw, "NAME")?;
            match parse_os_release_field(raw, "VERSION")
                .or_else(|| parse_os_release_field(raw, "VERSION_ID"))
            {
                Some(ver) => Some(format!("{name} {ver}")),
                None => Some(name),
            }
        })?;

        // Debian's PRETTY_NAME omits the point release (e.g. "13" instead of "13.8"),
        // whereas DEBIAN_VERSION_FULL or /etc/debian_version carries the full version.
        let full_ver = parse_os_release_field(raw, "DEBIAN_VERSION_FULL").or_else(|| {
            debian_version
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.chars().next().is_some_and(|c| c.is_ascii_digit()))
                .map(str::to_string)
        });
        let major_ver = parse_os_release_field(raw, "VERSION_ID");
        if let (Some(full), Some(major)) = (full_ver, major_ver)
            && full != major
            && full.starts_with(&format!("{major}."))
        {
            let target = format!(" {major} ");
            if pretty.contains(&target) {
                pretty = pretty.replacen(&target, &format!(" {full} "), 1);
            } else if pretty.ends_with(&format!(" {major}")) {
                let prefix_len = pretty.len() - major.len();
                pretty.replace_range(prefix_len.., &full);
            }
        }
        Some(pretty)
    });

    let kernel = kernel_release
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (kernel, distro) {
        (Some(k), Some(d)) => format!("Linux {k} · {d}"),
        (Some(k), None) => format!("Linux {k}"),
        (None, Some(d)) if d.to_ascii_lowercase().contains("linux") => d,
        (None, Some(d)) => format!("Linux · {d}"),
        (None, None) => "Linux".to_string(),
    }
}

async fn operating_system_display_name() -> &'static str {
    static DISPLAY_NAME: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    DISPLAY_NAME
        .get_or_init(|| async {
            match std::env::consts::OS {
                "linux" => {
                    let os_release = match tokio::fs::read_to_string("/etc/os-release").await {
                        Ok(content) => Some(content),
                        Err(_) => tokio::fs::read_to_string("/usr/lib/os-release").await.ok(),
                    };
                    let debian_version =
                        tokio::fs::read_to_string("/etc/debian_version").await.ok();
                    let kernel_release = tokio::fs::read_to_string("/proc/sys/kernel/osrelease")
                        .await
                        .ok();
                    format_linux_os_display_name(
                        os_release.as_deref(),
                        debian_version.as_deref(),
                        kernel_release.as_deref(),
                    )
                }
                "macos" => "MacOS".to_string(),
                "windows" => "Windows".to_string(),
                other => other.to_string(),
            }
        })
        .await
        .as_str()
}

fn operating_system_name() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "MacOS",
        "windows" => "Windows",
        other => other,
    }
}

fn configured_secret(
    settings: &std::collections::HashMap<String, String>,
    key: &str,
) -> Option<String> {
    non_empty_config_value(settings.get(key).cloned())
}

fn resolved_hardware_acceleration_setting(
    settings: &std::collections::HashMap<String, String>,
) -> &'static str {
    if let Some(raw) = settings.get("hardware_acceleration") {
        return normalize_hardware_acceleration(raw);
    }
    if settings
        .get("configuration_section_Encoding_EnableHardwareEncoding")
        .is_some_and(|v| v == "true")
    {
        return "auto";
    }
    "none"
}

async fn apply_hardware_acceleration(state: &ApiState, preference: &str) {
    let preference = normalize_hardware_acceleration(preference);
    let capabilities =
        emby_media::hardware::detect_hardware_acceleration(&state.config.ffmpeg_path, preference)
            .await;
    state
        .transcode_manager
        .set_hardware_acceleration(capabilities.clone())
        .await;
    match capabilities {
        Some(ref caps) => tracing::info!(
            backend = caps.backend.as_str(),
            codecs = ?caps.video_codecs,
            "Hardware transcoding updated"
        ),
        None if preference == "none" => {
            tracing::info!("Hardware transcoding disabled via settings")
        }
        None => tracing::warn!(
            preference,
            "No usable hardware acceleration device found; software transcoding will be used"
        ),
    }
}

fn masked_secret(secret: &Option<String>) -> Option<&'static str> {
    secret.as_ref().map(|_| "********")
}

async fn build_system_info(state: &ApiState) -> Value {
    let wake_on_lan_info = collect_wake_on_lan_info().await;
    json!({
        "SystemUpdateLevel": "Release",
        "OperatingSystemDisplayName": operating_system_display_name().await,
        "HasPendingRestart": false,
        "IsShuttingDown": false,
        "HasImageEnhancers": false,
        "OperatingSystem": operating_system_name(),
        "SupportsLibraryMonitor": true,
        "SupportsLocalPortConfiguration": true,
        "SupportsWakeServer": false,
        "WebSocketPortNumber": state.config.server_port as i32,
        "CompletedInstallations": [],
        "CanSelfRestart": state.can_control_server(),
        "CanSelfUpdate": false,
        "CanLaunchWebBrowser": false,
        "HttpServerPortNumber": state.config.server_port as i32,
        "SupportsHttps": false,
        "HttpsPortNumber": 8920,
        "HasUpdateAvailable": false,
        "SupportsAutoRunAtStartup": false,
        "HardwareAccelerationRequiresPremiere": true,
        "WakeOnLanInfo": wake_on_lan_info,
        "IsInMaintenanceMode": false,
        "LocalAddresses": [],
        "RemoteAddresses": [],
        "ServerName": DEFAULT_SERVER_NAME,
        "Version": linlang_version(),
        "Id": state.config.server_id.clone()
    })
}

async fn get_system_info(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    let mut info = build_system_info(&state).await;
    if let Some(server_name) = state.runtime_config.read().await.server_name.clone() {
        info["ServerName"] = json!(server_name);
    }
    Json(info)
}

async fn get_public_system_info(State(state): State<ApiState>) -> impl IntoResponse {
    let server_name = state
        .runtime_config
        .read()
        .await
        .server_name
        .clone()
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
    Json(json!({
        "LocalAddresses": [],
        "RemoteAddresses": [],
        "ServerName": server_name,
        "Version": linlang_version(),
        "Id": state.config.server_id
    }))
}

// Emby does not expose a HEAD representation for the public server-info route.
// Avoid Axum's default HEAD-to-GET behavior, which otherwise returned a 200 here.
async fn get_public_system_info_head() -> Response {
    // Emby intentionally rejects HEAD on this public GET endpoint. Its response
    // advertises a 38-byte representation (rather than deriving the generic
    // fallback message from the request path), so preserve that wire contract.
    let mut response = crate::router::emby_file_not_found_head_response("");
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        axum::http::HeaderValue::from_static("38"),
    );
    response
}

async fn ping() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain")],
        "Emby Server",
    )
}

/// GET /System/Logs/Query — 符合 openapi.json QueryResult_LogFile
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct LogFilesQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
}

async fn collect_log_files(state: &ApiState) -> AppResult<Vec<Value>> {
    let log_dir = state.config.data_dir.join("logs");
    let mut files: Vec<Value> = Vec::new();
    let mut entries = match tokio::fs::read_dir(&log_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(error) => {
            return Err(AppError::InternalError(format!(
                "Cannot read log directory: {error}"
            )));
        }
    };
    while let Some(entry) = entries.next_entry().await.map_err(|error| {
        AppError::InternalError(format!("Cannot enumerate log directory: {error}"))
    })? {
        if let Some(name) = entry.file_name().to_str()
            && (name.ends_with(".log")
                || name.ends_with(".txt")
                || name.starts_with("linlangserver.log."))
        {
            let meta = entry.metadata().await.map_err(|error| {
                AppError::InternalError(format!("Cannot inspect log file '{name}': {error}"))
            })?;
            let size = meta.len();
            let modified = meta
                .modified()
                .ok()
                .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339());
            let created = meta
                .created()
                .ok()
                .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339());
            files.push(json!({
                "Name": name,
                "Size": size,
                "DateCreated": created,
                "DateModified": modified,
            }));
        }
    }
    // 按修改时间倒序
    files.sort_by(|a, b| {
        let ta = a["DateModified"].as_str().unwrap_or("");
        let tb = b["DateModified"].as_str().unwrap_or("");
        tb.cmp(ta)
    });
    Ok(files)
}

/// GET /System/Logs — 返回日志文件数组（符合 Emby 4.10 契约）
async fn list_log_files(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let files = collect_log_files(&state).await?;
    Ok(Json(files))
}

async fn query_log_files(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<LogFilesQuery>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let files = collect_log_files(&state).await?;
    let total = files.len() as i64;
    let start = query.start_index.unwrap_or(0).max(0) as usize;
    let items = if let Some(limit) = query.limit {
        files
            .into_iter()
            .skip(start)
            .take(limit.max(0) as usize)
            .collect::<Vec<_>>()
    } else {
        files.into_iter().skip(start).collect::<Vec<_>>()
    };
    Ok(Json(json!({ "Items": items, "TotalRecordCount": total })))
}

async fn open_log_file(
    state: &ApiState,
    auth: &AuthenticatedUser,
    name: &str,
) -> AppResult<tokio::fs::File> {
    require_server_feature(state, auth, "ManageServer").await?;
    let safe_name = validate_log_name(name)?;
    let log_path = state.config.data_dir.join("logs").join(safe_name);
    tokio::fs::File::open(log_path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::NotFound(format!("Log file '{safe_name}' not found"))
        } else {
            AppError::InternalError(format!("Cannot read log file '{safe_name}': {error}"))
        }
    })
}

/// GET /System/Logs/{Name} — 返回日志文件内容（纯文本）
async fn get_log_by_name(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> AppResult<impl IntoResponse> {
    let file = open_log_file(&state, &auth, &name).await?;
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        axum::body::Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

/// Streams appended log lines after the client has loaded its initial history.
/// Subscribes to the in-process tracing broadcast channel (no disk polling) and
/// registers in `ws_connections` so session logout, user disable, device removal,
/// or admin demotion immediately terminates the stream.
async fn stream_log_lines(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
) -> AppResult<Response> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let safe_name = validate_log_name(&name)?.to_owned();
    let logs_dir = state.config.data_dir.join("logs");
    let log_path = logs_dir.join(&safe_name);
    // Subscribe BEFORE checking the file tail so no log line emitted during
    // upgrade can slip between the initial offset and the live stream.
    let log_rx = state.log_broadcast_tx.subscribe();
    let initial_offset = match tokio::fs::metadata(&log_path).await {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return Err(AppError::NotFound(format!("Log file '{name}' not found"))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::NotFound(format!("Log file '{name}' not found")));
        }
        Err(error) => {
            return Err(AppError::InternalError(format!(
                "Cannot inspect log file '{name}': {error}"
            )));
        }
    };
    let is_active_log = is_active_log_file(&logs_dir, &safe_name).await;

    Ok(ws
        .on_upgrade(move |socket| {
            stream_log_file(
                socket,
                state,
                auth,
                log_path,
                initial_offset,
                log_rx,
                is_active_log,
            )
        })
        .into_response())
}

async fn is_active_log_file(logs_dir: &std::path::Path, file_name: &str) -> bool {
    if file_name == "linlangserver.log" {
        return true;
    }
    let mut entries = match tokio::fs::read_dir(logs_dir).await {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    let mut latest: Option<(std::time::SystemTime, String)> = None;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("linlangserver.log") {
            continue;
        }
        let modified = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        if latest
            .as_ref()
            .is_none_or(|(best_time, _)| modified >= *best_time)
        {
            latest = Some((modified, name));
        }
    }
    latest.is_some_and(|(_, name)| name == file_name)
}

async fn send_log_lines(socket: &mut WebSocket, lines: Vec<String>) -> bool {
    if lines.is_empty() {
        return true;
    }
    let payload = json!({
        "MessageType": "LogLines",
        "Data": { "Lines": lines },
    });
    let Ok(payload) = serde_json::to_string(&payload) else {
        return true;
    };
    socket.send(Message::Text(payload.into())).await.is_ok()
}

async fn stream_log_file(
    mut socket: WebSocket,
    state: ApiState,
    auth: AuthenticatedUser,
    log_path: std::path::PathBuf,
    initial_offset: u64,
    mut log_rx: tokio::sync::broadcast::Receiver<String>,
    is_active_log: bool,
) {
    let session_key = format!("log-stream:{}:{}", auth.session_id, uuid::Uuid::new_v4());
    let (connection_id, mut revocation_rx) = state.register_ws_connection(
        session_key.clone(),
        auth.user_id,
        auth.device_id.clone(),
        &auth.token,
    );
    let _guard = WsConnectionGuard::new(state.clone(), session_key, connection_id);

    // Flush any bytes appended between the client's history fetch and the WS upgrade once.
    if let Ok(metadata) = tokio::fs::metadata(&log_path).await
        && metadata.len() > initial_offset
        && let Ok(mut file) = tokio::fs::File::open(&log_path).await
        && file
            .seek(std::io::SeekFrom::Start(initial_offset))
            .await
            .is_ok()
    {
        let max_bytes = (metadata.len() - initial_offset).min(MAX_STREAMED_LOG_BATCH_BYTES);
        let mut bytes = Vec::with_capacity(max_bytes as usize);
        if file.take(max_bytes).read_to_end(&mut bytes).await.is_ok() && !bytes.is_empty() {
            let lines: Vec<String> = String::from_utf8_lossy(&bytes)
                .lines()
                .map(ToOwned::to_owned)
                .collect();
            if !send_log_lines(&mut socket, lines).await {
                return;
            }
        }
    }

    let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(30));
    ping_interval.tick().await;

    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(_)) => {}
            },
            revoked = revocation_rx.recv() => {
                if matches!(revoked, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            _ = ping_interval.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            received = log_rx.recv(), if is_active_log => match received {
                Ok(first_line) => {
                    // Drain any immediately queued lines into one WebSocket frame.
                    let mut lines = vec![first_line];
                    while lines.len() < 64 {
                        match log_rx.try_recv() {
                            Ok(line) => lines.push(line),
                            Err(_) => break,
                        }
                    }
                    if !send_log_lines(&mut socket, lines).await {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    let notice = format!("[linlang] log stream lagged; skipped {skipped} lines");
                    if !send_log_lines(&mut socket, vec![notice]).await {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

fn validate_log_name(name: &str) -> AppResult<&str> {
    let mut components = std::path::Path::new(name).components();
    let valid = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if !valid || name.is_empty() {
        return Err(AppError::ValidationError("Invalid log file name".into()));
    }
    Ok(name)
}

/// 兼容旧路径 GET /System/Logs/Log?name=xxx
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct LogCompatQuery {
    name: Option<String>,
}

async fn get_log_compat(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<LogCompatQuery>,
) -> AppResult<impl IntoResponse> {
    let name = q.name.unwrap_or_else(|| "linlangserver.log".into());
    get_log_by_name(State(state), Extension(auth), axum::extract::Path(name)).await
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ActivityLogQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    min_date: Option<String>,
}

fn activity_min_date_error(value: &str) -> AppError {
    let normalized = if value.ends_with('Z') {
        value.to_owned()
    } else {
        format!("{value}Z")
    };
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: if value.chars().next().is_some_and(char::is_alphabetic) {
            format!(
                "The string '{normalized}' was not recognized as a valid DateTime. There is an unknown word starting at index '0'."
            )
        } else {
            format!("String '{normalized}' was not recognized as a valid DateTime.")
        },
    }
}

fn parse_activity_min_date(value: &str) -> AppResult<chrono::DateTime<chrono::Utc>> {
    if let Ok(value) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(value.with_timezone(&chrono::Utc));
    }
    if let Ok(value) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Ok(value.and_time(chrono::NaiveTime::MIN).and_utc());
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%m/%d/%Y",
        "%m/%d/%Y %H:%M",
        "%m/%d/%Y %H:%M:%S",
        "%m/%d/%Y %H:%M:%S%.f",
    ] {
        if let Ok(value) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Ok(value.and_utc());
        }
        if let Ok(value) = chrono::NaiveDate::parse_from_str(value, format) {
            return Ok(value.and_time(chrono::NaiveTime::MIN).and_utc());
        }
    }

    // .NET's ISO parser reports a more specific Gregorian-calendar failure
    // for an otherwise valid date prefix with an invalid day in a time value.
    let date_prefix = value.get(..10).unwrap_or_default();
    let has_iso_time = value
        .as_bytes()
        .get(10)
        .is_some_and(|separator| *separator == b'T' || *separator == b' ');
    let date_has_valid_month = date_prefix
        .get(5..7)
        .and_then(|month| month.parse::<u32>().ok())
        .is_some_and(|month| (1..=12).contains(&month));
    if has_iso_time
        && date_has_valid_month
        && date_prefix.len() == 10
        && chrono::NaiveDate::parse_from_str(date_prefix, "%Y-%m-%d").is_err()
    {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!(
                "The DateTime represented by the string '{normalized}' is not supported in calendar 'System.Globalization.GregorianCalendar'.",
                normalized = if value.ends_with('Z') {
                    value.to_owned()
                } else {
                    format!("{value}Z")
                },
            ),
        });
    }
    Err(activity_min_date_error(value))
}

async fn get_activity_log(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ActivityLogQuery>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.map(|value| value.max(0));
    let min_date = q
        .min_date
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(parse_activity_min_date)
        .transpose()?;
    let (rows, total) =
        emby_db::repo::activity::get_entries(&state.db, start, limit, min_date, q.limit.is_some())
            .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut item = serde_json::Map::new();
            item.insert("Id".into(), json!(r.id));
            item.insert("Name".into(), json!(r.name));
            item.insert("Type".into(), json!(r.r#type));
            if let Some(item_id) = r.item_id {
                item.insert("ItemId".into(), json!(item_id.to_string()));
            }
            item.insert("Date".into(), json!(emby_date(r.date)));
            if let Some(user_id) = r.activity_user_id {
                item.insert("UserId".into(), json!(user_id.to_string()));
            }
            if let Some(short_overview) = r.short_overview.as_deref() {
                item.insert("ShortOverview".into(), json!(short_overview));
            }
            if let Some(overview) = r.overview.as_deref() {
                item.insert("Overview".into(), json!(overview));
            }
            item.insert("Severity".into(), json!(r.severity));
            Value::Object(item)
        })
        .collect();
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": if q.limit.is_some() { total } else { 0 }
    })))
}

async fn control_server(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    action: ServerControl,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    if !state.request_server_control(action) {
        return Err(AppError::PlainText {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Server process control is unavailable.".into(),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn get_endpoint_info(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> AppResult<impl IntoResponse> {
    let (is_behind_proxy, local_networks) = client_network_settings(&state).await?;
    let peer_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    let client_ip =
        resolve_client_ip_with_networks(&headers, peer_ip, is_behind_proxy, &local_networks);

    Ok(Json(endpoint_info(client_ip, &local_networks)))
}

async fn get_wol_info(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    Json(collect_wake_on_lan_info().await)
}

async fn collect_wake_on_lan_info() -> Vec<Value> {
    {
        let snapshot = wake_on_lan_info_snapshot().read().await;
        if snapshot
            .refreshed_at
            .is_some_and(|refreshed_at| refreshed_at.elapsed() < WAKE_ON_LAN_INFO_TTL)
        {
            return snapshot.targets.clone();
        }
    }

    let mut snapshot = wake_on_lan_info_snapshot().write().await;
    if snapshot
        .refreshed_at
        .is_some_and(|refreshed_at| refreshed_at.elapsed() < WAKE_ON_LAN_INFO_TTL)
    {
        return snapshot.targets.clone();
    }

    match tokio::task::spawn_blocking(discover_wake_on_lan_info).await {
        Ok(targets) => {
            snapshot.targets = targets.clone();
            snapshot.refreshed_at = Some(Instant::now());
            targets
        }
        Err(error) => {
            tracing::warn!(%error, "Wake-on-LAN interface discovery task failed");
            snapshot.targets.clone()
        }
    }
}

fn discover_wake_on_lan_info() -> Vec<Value> {
    interface_mac_addresses()
        .into_iter()
        .map(|mac_address| {
            json!({
                "BroadcastAddress": "255.255.255.255",
                "MacAddress": mac_address,
                "Port": 9
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
// runtime-guard: allow-blocking(spawn_blocking-wol-discovery)
fn interface_mac_addresses() -> Vec<String> {
    let mut macs = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let interface_name = entry.file_name();
        if interface_name == "lo" {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path().join("address")) else {
            continue;
        };
        if let Some(mac) = normalize_mac_address(&raw) {
            macs.insert(mac);
        }
    }
    macs.into_iter().collect()
}

#[cfg(target_os = "macos")]
// runtime-guard: allow-blocking(spawn_blocking-wol-discovery)
fn interface_mac_addresses() -> Vec<String> {
    let Ok(output) = std::process::Command::new("ifconfig").arg("-a").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut macs = BTreeSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("ether") {
            continue;
        }
        if let Some(mac) = fields.next().and_then(normalize_mac_address) {
            macs.insert(mac);
        }
    }
    macs.into_iter().collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn interface_mac_addresses() -> Vec<String> {
    Vec::new()
}

fn normalize_mac_address(value: &str) -> Option<String> {
    let normalized: String = value
        .chars()
        .filter(|character| character.is_ascii_hexdigit())
        .collect();
    if normalized.len() != 12
        || normalized == "000000000000"
        || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(normalized.to_ascii_uppercase())
}

pub(crate) async fn require_server_feature(
    state: &ApiState,
    auth: &AuthenticatedUser,
    feature: &str,
) -> AppResult<()> {
    if auth.is_admin {
        return Ok(());
    }
    let name = emby_db::repo::users::get_by_id(&state.db, auth.user_id)
        .await?
        .map(|user| user.name)
        .unwrap_or_else(|| "Unknown".into());
    Err(AppError::PlainText {
        status: StatusCode::FORBIDDEN,
        message: server_feature_denied_message(&name, feature),
    })
}

fn server_feature_denied_message(name: &str, feature: &str) -> String {
    format!("User {name} does not have access to {feature} feature.")
}

async fn get_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    // Emby permits authenticated users to call this endpoint but returns an
    // empty configuration object unless the caller can manage the server.
    if !auth.is_admin {
        return Ok(Json(json!({})));
    }
    let port = state.config.server_port as i64;

    // 读取运行时配置
    let rt = state.runtime_config.read().await;
    let server_name = rt
        .server_name
        .clone()
        .unwrap_or_else(|| DEFAULT_SERVER_NAME.to_string());
    let metadata_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let metadata_country = rt
        .metadata_country_code
        .clone()
        .unwrap_or_else(|| "US".into());
    let playback_track_preferences = rt.playback_track_preferences.clone();
    drop(rt);

    // 从数据库读取其他持久化配置
    let db_settings = emby_db::repo::settings::get_all(&state.db).await?;
    let playback_track_preferences = db_settings
        .get(PLAYBACK_TRACK_PREFERENCES_SETTING_KEY)
        .map(String::as_str)
        .map(PlaybackTrackPreferences::from_json_str)
        .unwrap_or(playback_track_preferences);

    let bool_setting =
        |key: &str, default: bool| db_settings.get(key).map(|v| v == "true").unwrap_or(default);
    let num_setting = |key: &str, default: i64| {
        db_settings
            .get(key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(default)
    };
    let str_setting = |key: &str, default: &str| {
        db_settings
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    let log_level = db_settings
        .get("log_level")
        .and_then(|value| normalize_log_level(value).ok())
        .unwrap_or("info")
        .to_ascii_uppercase();
    let list_setting = |key: &str, default: Vec<&str>| {
        db_settings
            .get(key)
            .map(|v| {
                v.split(',')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| default.into_iter().map(String::from).collect())
    };
    let public_port = num_setting("public_port", port);
    Ok(Json(json!({
        "EnableUPnP": false,
        "PublicPort": public_port,
        "PublicHttpsPort": num_setting("public_https_port", 8920),
        "HttpServerPortNumber": port,
        "HttpsPortNumber": num_setting("https_port_number", 8920),
        "EnableHttps": bool_setting("enable_https", false),
        "IsPortAuthorized": true,
        "AutoRunWebApp": bool_setting("auto_run_web_app", true),
        "EnableRemoteAccess": bool_setting("enable_remote_access", true),
        "LogAllQueryTimes": bool_setting("log_all_query_times", false),
        "DisableOutgoingIPv6": bool_setting("disable_outgoing_ipv6", false),
        "EnableCaseSensitiveItemIds": bool_setting("enable_case_sensitive_item_ids", true),
        "PreferredMetadataLanguage": metadata_lang,
        "MetadataCountryCode": metadata_country,
        "SortRemoveWords": list_setting("sort_remove_words", vec!["the", "a", "an", "das", "der", "el", "la"]),
        "LibraryMonitorDelaySeconds": num_setting("library_monitor_delay_seconds", 90),
        "EnableDashboardResponseCaching": bool_setting("enable_dashboard_response_caching", true),
        "ImageSavingConvention": str_setting("image_saving_convention", "Compatible"),
        "EnableAutomaticRestart": bool_setting("enable_automatic_restart", false),
        "ServerName": server_name,
        "PreferredDetectedRemoteAddressFamily": str_setting("preferred_detected_remote_address_family", "InterNetwork"),
        "UICulture": str_setting("ui_culture", "zh-CN"),
        "RemoteClientBitrateLimit": num_setting("remote_client_bitrate_limit", 0),
        "LocalNetworkSubnets": list_setting("local_network_subnets", vec![]),
        "LocalNetworkAddresses": list_setting("local_network_addresses", vec![]),
        "EnableExternalContentInSuggestions": bool_setting("enable_external_content_in_suggestions", false),
        "RequireHttps": bool_setting("require_https", false),
        "IsBehindProxy": bool_setting("is_behind_proxy", false),
        "RemoteIPFilter": list_setting("remote_ip_filter", vec![]),
        "IsRemoteIPFilterBlacklist": bool_setting("is_remote_ip_filter_blacklist", false),
        "ImageExtractionTimeoutMs": num_setting("image_extraction_timeout_ms", 0),
        "PathSubstitutions": [],
        "UninstalledPlugins": ["MovieDb.dll", "CoverArt.dll", "Lastfm.dll", "EmbyIcons.dll"],
        "CollapseVideoFolders": bool_setting("collapse_video_folders", false),
        "EnableOriginalTrackTitles": bool_setting("enable_original_track_titles", false),
        "VacuumDatabaseOnStartup": bool_setting("vacuum_database_on_startup", false),
        "SimultaneousStreamLimit": num_setting("simultaneous_stream_limit", 0),
        "MaxConcurrentTranscodes": num_setting(
            "max_concurrent_transcodes",
            DEFAULT_MAX_CONCURRENT_TRANSCODES as i64,
        ),
        "ImageRenderConcurrency": num_setting(
            "image_render_concurrency",
            default_image_render_concurrency() as i64,
        ),
        "ItemDetailCacheLimit": num_setting(
            "item_detail_cache_limit",
            DEFAULT_ITEM_DETAIL_CACHE_LIMIT as i64,
        ),
        "ItemDtoConcurrency": num_setting(
            "item_dto_concurrency",
            default_item_dto_concurrency() as i64,
        ),
        "PasswordVerificationConcurrency": num_setting(
            "password_verification_concurrency",
            default_password_verification_concurrency() as i64,
        ),
        "DatabaseMaxConnections": num_setting(
            "database_max_connections",
            i64::from(state.config.database_max_connections),
        ),
        "ActiveDatabaseMaxConnections": i64::from(state.config.database_max_connections),
        "DatabaseMaxConnectionsEnvOverride": database_max_connections_env_override().is_some(),
        "HardwareAcceleration": resolved_hardware_acceleration_setting(&db_settings),
        "EnableHardwareEncoding": resolved_hardware_acceleration_setting(&db_settings) != "none",
        "AllowHwTranscodeSoftwareFallback": bool_setting(
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback",
            false,
        ),
        "EnableSubtitleExtraction": bool_setting(
            "configuration_section_Encoding_EnableSubtitleExtraction",
            false,
        ),
        "EnableOnTheFlyAttachmentExtraction": bool_setting(
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction",
            false,
        ),
        "EnableLanDiscovery": bool_setting("discovery_enabled", true),
        "LanDiscoveryAdvertiseUrl": str_setting("discovery_advertise_url", ""),
        "ScanDeleteProtectMinItems": num_setting(
            "scan_delete_protect_min_items",
            DEFAULT_SCAN_DELETE_PROTECT_MIN_ITEMS as i64,
        ),
        "ScanDeleteProtectMaxRatioPercent": num_setting(
            "scan_delete_protect_max_ratio_percent",
            DEFAULT_SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT as i64,
        ),
        "DatabaseCacheSizeMB": num_setting("database_cache_size_mb", 128),
        "EnableSqLiteMmio": bool_setting("enable_sqlite_mmio", false),
        "PlaylistsUpgradedToM3U": bool_setting("playlists_upgraded_to_m3u", true),
        "ImageExtractorUpgraded1": bool_setting("image_extractor_upgraded1", true),
        "EnablePeopleLetterSubFolders": bool_setting("enable_people_letter_sub_folders", true),
        "OptimizeDatabaseOnShutdown": bool_setting("optimize_database_on_shutdown", true),
        "DatabaseAnalysisLimit": num_setting("database_analysis_limit", 400),
        "MaxLibraryDatabaseConnections": num_setting("max_library_database_connections", 5),
        "MaxAuthDbConnections": num_setting("max_auth_db_connections", 5),
        "MaxOtherDbConnections": num_setting("max_other_db_connections", 3),
        "DisableAsyncIO": bool_setting("disable_async_io", false),
        "MigratedToUserItemShares8": bool_setting("migrated_to_user_item_shares8", true),
        "MigratedLibraryOptionsToDb": bool_setting("migrated_library_options_to_db", true),
        "AllowLegacyLocalNetworkPassword": bool_setting("allow_legacy_local_network_password", false),
        "EnableSavedMetadataForPeople": bool_setting("enable_saved_metadata_for_people", false),
        "TvChannelsRefreshed": bool_setting("tv_channels_refreshed", true),
        "ProxyHeaderMode": str_setting("proxy_header_mode", "AllAddresses"),
        "IsInMaintenanceMode": bool_setting("is_in_maintenance_mode", false),
        "EnableDebugLevelLogging": bool_setting("enable_debug_level_logging", false),
        "LogLevel": log_level,
        "EnableAutoUpdate": bool_setting("enable_auto_update", true),
        "LogFileRetentionDays": num_setting("log_file_retention_days", 3),
        "RunAtStartup": bool_setting("run_at_startup", true),
        "IsStartupWizardCompleted": true,
        "PlaybackTrackPreferences": playback_track_preferences
    })))
}

async fn get_metadata_provider_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<emby_dto::admin::MetadataProviderSettings>> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let tmdb = configured_secret(&settings, "tmdb_api_key");
    let tvdb = configured_secret(&settings, "tvdb_api_key");
    let fanart = configured_secret(&settings, "fanart_api_key");
    let bangumi = configured_secret(&settings, "bangumi_access_token");
    let opensubtitles = configured_secret(&settings, "opensubtitles_api_key");
    let opensubtitles_password = configured_secret(&settings, "opensubtitles_password");
    let opensubtitles_username = configured_secret(&settings, "opensubtitles_username");
    let configured_username = opensubtitles_username.is_some();
    Ok(Json(emby_dto::admin::MetadataProviderSettings {
        tmdb_api_key: masked_secret(&tmdb).map(str::to_owned),
        tmdb_api_key_configured: tmdb.is_some(),
        tvdb_api_key: masked_secret(&tvdb).map(str::to_owned),
        tvdb_api_key_configured: tvdb.is_some(),
        fanart_api_key: masked_secret(&fanart).map(str::to_owned),
        fanart_api_key_configured: fanart.is_some(),
        bangumi_access_token: masked_secret(&bangumi).map(str::to_owned),
        bangumi_access_token_configured: bangumi.is_some(),
        open_subtitles_api_key: masked_secret(&opensubtitles).map(str::to_owned),
        open_subtitles_api_key_configured: opensubtitles.is_some(),
        open_subtitles_username: opensubtitles_username.unwrap_or_default(),
        open_subtitles_username_configured: configured_username,
        open_subtitles_password: masked_secret(&opensubtitles_password).map(str::to_owned),
        open_subtitles_password_configured: opensubtitles_password.is_some(),
        http_proxy: settings.get("http_proxy").cloned().unwrap_or_default(),
    }))
}

fn stage_bounded_i64(
    body: &Value,
    db_updates: &mut Vec<(&'static str, Option<String>)>,
    key: &'static str,
    field: &str,
    min: i64,
    max: i64,
) -> AppResult<Option<i64>> {
    let Some(value) = body.get(field).and_then(Value::as_i64) else {
        return Ok(None);
    };
    if !(min..=max).contains(&value) {
        return Err(AppError::ValidationError(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    db_updates.push((key, Some(value.to_string())));
    Ok(Some(value))
}

fn stage_playback_track_preferences(
    body: &Value,
    db_updates: &mut Vec<(&'static str, Option<String>)>,
) -> AppResult<Option<PlaybackTrackPreferences>> {
    let Some(raw) = body.get("PlaybackTrackPreferences") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    if !raw.is_object() {
        return Err(AppError::ValidationError(
            "PlaybackTrackPreferences must be a JSON object".into(),
        ));
    }
    let prefs = PlaybackTrackPreferences::from_json_value(raw);
    let encoded = serde_json::to_string(&prefs).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize PlaybackTrackPreferences: {error}"
        ))
    })?;
    db_updates.push((PLAYBACK_TRACK_PREFERENCES_SETTING_KEY, Some(encoded)));
    Ok(Some(prefs))
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn update_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let _config_guard = state.system_config_update_lock.lock().await;

    let mut db_updates: Vec<(&'static str, Option<String>)> = Vec::new();

    // 辅助宏：从 body 提取字段并暂存到同一事务批次
    macro_rules! save_str {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_str()) {
                db_updates.push(($key, Some(v.to_string())));
            }
        };
    }
    macro_rules! save_bool {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_bool()) {
                db_updates.push(($key, Some(if v { "true" } else { "false" }.to_string())));
            }
        };
    }
    macro_rules! save_num {
        ($key:expr, $field:expr) => {
            if let Some(v) = body.get($field).and_then(|v| v.as_i64()) {
                db_updates.push(($key, Some(v.to_string())));
            }
        };
    }
    macro_rules! save_arr {
        ($key:expr, $field:expr) => {
            if let Some(arr) = body.get($field).and_then(|v| v.as_array()) {
                let joined = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(",");
                db_updates.push(($key, Some(joined)));
            }
        };
    }

    // 1. 先完整校验所有输入，避免中途失败留下半更新状态
    let server_name_update = match body.get("ServerName").and_then(|value| value.as_str()) {
        Some(server_name) => {
            let server_name = server_name.trim();
            if server_name.is_empty() {
                return Err(AppError::ValidationError(
                    "ServerName cannot be empty".to_string(),
                ));
            }
            db_updates.push(("server_name", Some(server_name.to_string())));
            Some(server_name.to_string())
        }
        None => None,
    };

    let validated_log_level = match body.get("LogLevel").and_then(|value| value.as_str()) {
        Some(log_level) => {
            let level = state
                .validate_log_level(log_level)
                .map_err(AppError::ValidationError)?;
            db_updates.push(("log_level", Some(level.to_ascii_uppercase())));
            Some(level)
        }
        None => None,
    };

    let max_concurrent_transcodes_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "max_concurrent_transcodes",
        "MaxConcurrentTranscodes",
        1,
        MAX_CONCURRENT_TRANSCODES_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let image_render_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "image_render_concurrency",
        "ImageRenderConcurrency",
        1,
        MAX_IMAGE_RENDER_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let item_detail_cache_limit_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "item_detail_cache_limit",
        "ItemDetailCacheLimit",
        MIN_ITEM_DETAIL_CACHE_LIMIT as i64,
        MAX_ITEM_DETAIL_CACHE_LIMIT as i64,
    )?
    .map(|value| value as usize);
    let item_dto_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "item_dto_concurrency",
        "ItemDtoConcurrency",
        1,
        MAX_ITEM_DTO_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    let password_verification_concurrency_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "password_verification_concurrency",
        "PasswordVerificationConcurrency",
        1,
        MAX_PASSWORD_VERIFICATION_CONCURRENCY as i64,
    )?
    .map(|value| value as usize);
    stage_bounded_i64(
        &body,
        &mut db_updates,
        "database_max_connections",
        "DatabaseMaxConnections",
        i64::from(MIN_DATABASE_MAX_CONNECTIONS),
        i64::from(MAX_DATABASE_MAX_CONNECTIONS),
    )?;
    stage_bounded_i64(
        &body,
        &mut db_updates,
        "log_file_retention_days",
        "LogFileRetentionDays",
        1,
        90,
    )?;

    let http_proxy_update = match body.get("HttpProxy").and_then(|v| v.as_str()) {
        Some(proxy) => {
            let proxy = proxy.trim();
            if !proxy.is_empty() {
                reqwest::Proxy::all(proxy).map_err(|error| {
                    AppError::ValidationError(format!("Invalid HTTP proxy URL: {error}"))
                })?;
            }
            db_updates.push(("http_proxy", Some(proxy.to_string())));
            Some(if proxy.is_empty() {
                None
            } else {
                Some(proxy.to_string())
            })
        }
        None => None,
    };

    let hardware_acceleration_update: Option<&'static str> =
        if let Some(raw) = body.get("HardwareAcceleration").and_then(Value::as_str) {
            let trimmed = raw.trim().to_ascii_lowercase();
            let normalized = match trimmed.as_str() {
                "none" => "none",
                "auto" => "auto",
                "vaapi" => "vaapi",
                "qsv" => "qsv",
                "nvenc" => "nvenc",
                _ => {
                    return Err(AppError::ValidationError(
                        "HardwareAcceleration must be one of: none, auto, vaapi, qsv, nvenc".into(),
                    ));
                }
            };
            db_updates.push(("hardware_acceleration", Some(normalized.to_string())));
            db_updates.push((
                "configuration_section_Encoding_EnableHardwareEncoding",
                Some(
                    if normalized != "none" {
                        "true"
                    } else {
                        "false"
                    }
                    .to_string(),
                ),
            ));
            Some(normalized)
        } else if let Some(enabled) = body.get("EnableHardwareEncoding").and_then(Value::as_bool) {
            let normalized = if enabled { "auto" } else { "none" };
            db_updates.push(("hardware_acceleration", Some(normalized.to_string())));
            db_updates.push((
                "configuration_section_Encoding_EnableHardwareEncoding",
                Some(if enabled { "true" } else { "false" }.to_string()),
            ));
            Some(normalized)
        } else {
            None
        };

    let hw_software_fallback_update = body
        .get("AllowHwTranscodeSoftwareFallback")
        .and_then(Value::as_bool);
    if let Some(enabled) = hw_software_fallback_update {
        db_updates.push((
            "configuration_section_Encoding_AllowHwTranscodeSoftwareFallback",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let subtitle_extraction_update = body
        .get("EnableSubtitleExtraction")
        .and_then(Value::as_bool);
    if let Some(enabled) = subtitle_extraction_update {
        db_updates.push((
            "configuration_section_Encoding_EnableSubtitleExtraction",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let attachment_extraction_update = body
        .get("EnableOnTheFlyAttachmentExtraction")
        .and_then(Value::as_bool);
    if let Some(enabled) = attachment_extraction_update {
        db_updates.push((
            "configuration_section_Encoding_EnableOnTheFlyAttachmentExtraction",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let discovery_enabled_update = body.get("EnableLanDiscovery").and_then(Value::as_bool);
    if let Some(enabled) = discovery_enabled_update {
        db_updates.push((
            "discovery_enabled",
            Some(if enabled { "true" } else { "false" }.to_string()),
        ));
    }

    let discovery_advertise_url_update =
        match body.get("LanDiscoveryAdvertiseUrl").and_then(Value::as_str) {
            Some(url) => {
                let trimmed = url.trim().trim_end_matches('/');
                if !trimmed.is_empty()
                    && !trimmed.starts_with("http://")
                    && !trimmed.starts_with("https://")
                {
                    return Err(AppError::ValidationError(
                        "LanDiscoveryAdvertiseUrl must start with http:// or https://".into(),
                    ));
                }
                if trimmed.is_empty() {
                    db_updates.push(("discovery_advertise_url", None));
                    Some(None)
                } else {
                    db_updates.push(("discovery_advertise_url", Some(trimmed.to_string())));
                    Some(Some(trimmed.to_string()))
                }
            }
            None => None,
        };

    let scan_delete_protect_min_items_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "scan_delete_protect_min_items",
        "ScanDeleteProtectMinItems",
        0,
        1_000_000,
    )?
    .map(|value| value as usize);
    let scan_delete_protect_max_ratio_update = stage_bounded_i64(
        &body,
        &mut db_updates,
        "scan_delete_protect_max_ratio_percent",
        "ScanDeleteProtectMaxRatioPercent",
        0,
        100,
    )?
    .map(|value| value as u8);

    let playback_track_preferences_update =
        stage_playback_track_preferences(&body, &mut db_updates)?;

    save_str!("ui_culture", "UICulture");
    save_str!("login_disclaimer", "LoginDisclaimer");
    save_str!("custom_css", "CustomCss");
    save_str!("cache_path", "CachePath");
    save_str!("proxy_header_mode", "ProxyHeaderMode");
    save_str!("preferred_metadata_language", "PreferredMetadataLanguage");
    save_str!("metadata_country_code", "MetadataCountryCode");
    save_bool!("enable_remote_access", "EnableRemoteAccess");
    save_bool!("is_behind_proxy", "IsBehindProxy");
    save_bool!(
        "enable_case_sensitive_item_ids",
        "EnableCaseSensitiveItemIds"
    );
    save_bool!("download_images_in_advance", "DownloadImagesInAdvance");
    save_bool!("save_local_metadata", "SaveLocalMetadata");
    save_num!("public_port", "PublicPort");
    save_num!("remote_client_bitrate_limit", "RemoteClientBitrateLimit");
    save_num!(
        "library_monitor_delay_seconds",
        "LibraryMonitorDelaySeconds"
    );
    save_num!("simultaneous_stream_limit", "SimultaneousStreamLimit");
    save_arr!("local_network_subnets", "LocalNetworkSubnets");
    save_arr!("local_network_addresses", "LocalNetworkAddresses");
    save_arr!("remote_ip_filter", "RemoteIPFilter");
    save_arr!("sort_remove_words", "SortRemoveWords");

    // TMDB/TVDB/fanart/Bangumi/OpenSubtitles key — 非脱敏值才更新；空值表示清除数据库覆盖项。
    let mut extract_masked_secret =
        |field: &str, db_key: &'static str, trim: bool| -> Option<Option<String>> {
            let raw = body.get(field).and_then(|v| v.as_str())?;
            let value = if trim { raw.trim() } else { raw };
            if value.contains("***") {
                return None;
            }
            if value.is_empty() {
                db_updates.push((db_key, None));
                Some(None)
            } else {
                db_updates.push((db_key, Some(value.to_string())));
                Some(Some(value.to_string()))
            }
        };
    let tmdb_update = extract_masked_secret("TmdbApiKey", "tmdb_api_key", true);
    let tvdb_update = extract_masked_secret("TvdbApiKey", "tvdb_api_key", true);
    let fanart_update = extract_masked_secret("FanartApiKey", "fanart_api_key", true);
    let bangumi_update = extract_masked_secret("BangumiAccessToken", "bangumi_access_token", true);
    let opensubtitles_key_update =
        extract_masked_secret("OpenSubtitlesApiKey", "opensubtitles_api_key", true);
    let opensubtitles_password_update =
        extract_masked_secret("OpenSubtitlesPassword", "opensubtitles_password", false);
    let opensubtitles_username_update = body
        .get("OpenSubtitlesUsername")
        .and_then(|v| v.as_str())
        .map(|username| {
            db_updates.push(("opensubtitles_username", Some(username.to_string())));
            if username.is_empty() {
                None
            } else {
                Some(username.to_string())
            }
        });

    let branding_updated = body
        .get("LoginDisclaimer")
        .and_then(Value::as_str)
        .is_some()
        || body.get("CustomCss").and_then(Value::as_str).is_some();

    // 2. 单事务提交所有持久化配置
    let batch_refs: Vec<(&str, Option<&str>)> = db_updates
        .iter()
        .map(|(key, value)| (*key, value.as_deref()))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &batch_refs).await?;
    if branding_updated {
        crate::routes::misc::invalidate_branding_cache(&state);
    }

    // 3. 应用进程内日志级别并一次性获取写锁热更新 RuntimeConfig
    if let Some(level) = validated_log_level {
        state
            .set_log_level(level)
            .map_err(AppError::ValidationError)?;
        tracing::info!(log_level = level, "Log level updated via admin UI");
    }

    {
        let mut rt = state.runtime_config.write().await;
        if let Some(value) = tmdb_update {
            rt.tmdb_api_key = value;
            tracing::info!("TMDB API key updated via admin UI");
        }
        if let Some(value) = tvdb_update {
            rt.tvdb_api_key = value;
            tracing::info!("TVDB API key updated via admin UI");
        }
        if let Some(value) = fanart_update {
            rt.fanart_api_key = value;
            tracing::info!("fanart.tv API key updated via admin UI");
        }
        if let Some(value) = bangumi_update {
            rt.bangumi_access_token = value;
            tracing::info!("Bangumi access token updated via admin UI");
        }
        if let Some(value) = opensubtitles_key_update {
            rt.opensubtitles_api_key = value;
            tracing::info!("OpenSubtitles API key updated via admin UI");
        }
        if let Some(value) = opensubtitles_username_update {
            rt.opensubtitles_username = value;
        }
        if let Some(value) = opensubtitles_password_update {
            rt.opensubtitles_password = value;
            tracing::info!("OpenSubtitles password updated via admin UI");
        }
        if let Some(value) = http_proxy_update {
            let configured = value.is_some();
            rt.http_proxy = value;
            tracing::info!(
                "HTTP proxy updated: {}",
                if configured { "configured" } else { "cleared" }
            );
        }
        if let Some(v) = server_name_update {
            rt.server_name = Some(v);
        }
        if let Some(v) = body
            .get("PreferredMetadataLanguage")
            .and_then(|v| v.as_str())
        {
            rt.preferred_metadata_language = Some(v.to_string());
        }
        if let Some(v) = body.get("MetadataCountryCode").and_then(|v| v.as_str()) {
            rt.metadata_country_code = Some(v.to_string());
        }
        if let Some(v) = hardware_acceleration_update {
            rt.hardware_acceleration = v.to_string();
        }
        if let Some(v) = hw_software_fallback_update {
            rt.allow_hw_transcode_software_fallback = v;
        }
        if let Some(v) = subtitle_extraction_update {
            rt.enable_subtitle_extraction = v;
        }
        if let Some(v) = attachment_extraction_update {
            rt.enable_on_the_fly_attachment_extraction = v;
        }
        if body.get("IsBehindProxy").is_some()
            || body.get("LocalNetworkSubnets").is_some()
            || body.get("LocalNetworkAddresses").is_some()
        {
            rt.client_network = None;
        }
        if let Some(v) = discovery_enabled_update {
            rt.discovery_enabled = v;
        }
        if let Some(v) = discovery_advertise_url_update {
            rt.discovery_advertise_url = v;
        }
        if let Some(v) = scan_delete_protect_min_items_update {
            rt.scan_delete_protect_min_items = v;
        }
        if let Some(v) = scan_delete_protect_max_ratio_update {
            rt.scan_delete_protect_max_ratio_percent = v;
        }
        if let Some(prefs) = playback_track_preferences_update {
            rt.playback_track_preferences = prefs;
        }
    }

    if let Some(limit) = max_concurrent_transcodes_update {
        state.transcode_manager.set_max_concurrent(limit);
        tracing::info!(
            max_concurrent_transcodes = limit,
            "Max concurrent transcodes updated live via admin UI"
        );
    }

    if let Some(limit) = image_render_concurrency_update {
        state.set_image_render_concurrency(limit);
        tracing::info!(
            image_render_concurrency = limit,
            "Image render concurrency updated live via admin UI"
        );
    }

    if let Some(limit) = item_detail_cache_limit_update {
        state.set_item_detail_cache_limit(limit);
        tracing::info!(
            item_detail_cache_limit = limit,
            "Item detail local cache limit updated live via admin UI"
        );
    }

    if let Some(limit) = item_dto_concurrency_update {
        state.set_item_dto_concurrency(limit);
        tracing::info!(
            item_dto_concurrency = limit,
            "Item DTO concurrency updated live via admin UI"
        );
    }

    if let Some(limit) = password_verification_concurrency_update {
        state.set_password_verification_concurrency(limit);
        tracing::info!(
            password_verification_concurrency = limit,
            "Password verification concurrency updated live via admin UI"
        );
    }

    if let Some(preference) = hardware_acceleration_update {
        apply_hardware_acceleration(&state, preference).await;
    }

    Ok(StatusCode::NO_CONTENT)
}

fn config_section_defaults(key: &str) -> Option<Value> {
    match key {
        "Metadata" => Some(json!({
            "UseFileCreationTimeForDateAdded": true
        })),
        "Encoding" => Some(json!({
            "EncodingThreadCount": -1,
            "ExtractionThreadCount": 1,
            "DownMixAudioBoost": 2,
            "EnableThrottling": false,
            "ThrottleBufferSize": 120,
            "ThrottleHysteresis": 8,
            "ThrottlingMethod": "ByStreamBufferSize",
            "H264Crf": 23,
            "EnableHardwareEncoding": false,
            "AllowHwTranscodeSoftwareFallback": false,
            "EnableSubtitleExtraction": false,
            "EnableOnTheFlyAttachmentExtraction": false,
            "CodecConfigurations": [],
            "HardwareAccelerationMode": 1,
            "EnableHardwareToneMapping": false,
            "EnableSoftwareToneMapping": false,
            "TranscodingMaxWidth": 0,
            "EnableHevcEncoding": false
        })),
        _ => None,
    }
}

fn config_section_setting_key(section: &str, field: &str) -> String {
    format!("configuration_section_{section}_{field}")
}

fn config_value_matches_default(default: &Value, value: &Value) -> bool {
    match default {
        Value::Null => true,
        Value::Bool(_) => value.is_boolean(),
        Value::Number(_) => value.is_number(),
        Value::String(_) => value.is_string(),
        Value::Array(_) => value.is_array(),
        Value::Object(_) => value.is_object(),
    }
}

async fn read_config_section(state: &ApiState, key: &str) -> AppResult<Value> {
    let mut section = config_section_defaults(key).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })?;
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let Some(fields) = section.as_object_mut() else {
        return Ok(section);
    };
    for (field, value) in fields {
        let setting_key = config_section_setting_key(key, field);
        let Some(raw) = settings.get(&setting_key) else {
            continue;
        };
        let stored = match serde_json::from_str::<Value>(raw) {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(
                    section = key,
                    field = %field,
                    setting_key = %setting_key,
                    %error,
                    "Ignoring malformed JSON in configuration section setting"
                );
                continue;
            }
        };
        if config_value_matches_default(value, &stored) {
            *value = stored;
        }
    }
    Ok(section)
}

async fn get_config_section(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ReadServerConfiguration").await?;
    Ok(Json(read_config_section(&state, &key).await?))
}

async fn update_config_section(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(key): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let _config_guard = state.system_config_update_lock.lock().await;

    let defaults = config_section_defaults(&key).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Sequence contains no matching element".into(),
    })?;
    let body = body.as_object().ok_or_else(|| {
        AppError::ValidationError("Configuration section must be a JSON object".into())
    })?;
    let default_fields = defaults
        .as_object()
        .ok_or_else(|| AppError::InternalError("Invalid configuration section defaults".into()))?;

    let mut updates = Vec::new();
    let mut hardware_encoding_toggle: Option<bool> = None;
    let mut hw_software_fallback_toggle: Option<bool> = None;
    let mut subtitle_extraction_toggle: Option<bool> = None;
    let mut attachment_extraction_toggle: Option<bool> = None;
    for (field, value) in body {
        let Some(default) = default_fields.get(field) else {
            continue;
        };
        if !config_value_matches_default(default, value) {
            return Err(AppError::ValidationError(format!(
                "Invalid value for configuration field {field}"
            )));
        }
        if key == "Encoding" {
            match (field.as_str(), value.as_bool()) {
                ("EnableHardwareEncoding", Some(enabled)) => {
                    hardware_encoding_toggle = Some(enabled);
                }
                ("AllowHwTranscodeSoftwareFallback", Some(enabled)) => {
                    hw_software_fallback_toggle = Some(enabled);
                }
                ("EnableSubtitleExtraction", Some(enabled)) => {
                    subtitle_extraction_toggle = Some(enabled);
                }
                ("EnableOnTheFlyAttachmentExtraction", Some(enabled)) => {
                    attachment_extraction_toggle = Some(enabled);
                }
                _ => {}
            }
        }
        let encoded = serde_json::to_string(value)
            .map_err(|error| AppError::InternalError(error.to_string()))?;
        updates.push((config_section_setting_key(&key, field), encoded));
    }
    let effective_hw_preference = if let Some(enabled) = hardware_encoding_toggle {
        if enabled {
            // Preserve an explicitly selected hardware backend (`vaapi`, `qsv`,
            // `nvenc`) when the Encoding section is saved with hardware
            // encoding still enabled.
            let current = state
                .runtime_config
                .read()
                .await
                .hardware_acceleration
                .clone();
            if current.eq_ignore_ascii_case("none") || current.trim().is_empty() {
                Some("auto".to_string())
            } else {
                Some(current)
            }
        } else {
            Some("none".to_string())
        }
    } else {
        None
    };
    if let Some(ref preference) = effective_hw_preference {
        updates.push(("hardware_acceleration".to_string(), preference.clone()));
    }
    let refs: Vec<(&str, Option<&str>)> = updates
        .iter()
        .map(|(setting_key, encoded)| (setting_key.as_str(), Some(encoded.as_str())))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &refs).await?;
    if effective_hw_preference.is_some()
        || hw_software_fallback_toggle.is_some()
        || subtitle_extraction_toggle.is_some()
        || attachment_extraction_toggle.is_some()
    {
        let mut rt = state.runtime_config.write().await;
        if let Some(ref preference) = effective_hw_preference {
            rt.hardware_acceleration = preference.clone();
        }
        if let Some(enabled) = hw_software_fallback_toggle {
            rt.allow_hw_transcode_software_fallback = enabled;
        }
        if let Some(enabled) = subtitle_extraction_toggle {
            rt.enable_subtitle_extraction = enabled;
        }
        if let Some(enabled) = attachment_extraction_toggle {
            rt.enable_on_the_fly_attachment_extraction = enabled;
        }
    }
    if let Some(ref preference) = effective_hw_preference {
        apply_hardware_acceleration(&state, preference).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct ScheduledTasksQuery {
    is_hidden: Option<bool>,
    is_enabled: Option<bool>,
}

fn scheduled_task_json(task: emby_db::repo::tasks::ScheduledTaskRow) -> Value {
    let mut result = json!({
        "Name": task.name,
        "State": task.state,
        "Id": task.id,
        "LastExecutionResult": task.last_execution_result,
        "Triggers": task.triggers,
        "Description": task.description.unwrap_or_default(),
        "Category": task.category.unwrap_or_default(),
        "IsHidden": task.is_hidden,
        "Key": task.key,
    });
    if let Some(progress) = task.current_progress {
        result["CurrentProgressPercentage"] = json!(progress);
    }
    result
}

async fn list_scheduled_tasks(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<ScheduledTasksQuery>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    let tasks = emby_db::repo::tasks::list(&state.db, query.is_hidden, query.is_enabled)
        .await?
        .into_iter()
        .map(scheduled_task_json)
        .collect::<Vec<_>>();
    Ok(Json(tasks))
}

async fn get_scheduled_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    let task = emby_db::repo::tasks::get_by_id(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        })?;
    Ok(Json(scheduled_task_json(task)))
}

async fn update_task_triggers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    if emby_db::repo::tasks::get_by_id(&state.db, &id)
        .await?
        .is_none()
    {
        return Err(AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        });
    }
    emby_db::repo::tasks::validate_triggers(&body).map_err(AppError::ValidationError)?;
    let _ = emby_db::repo::tasks::set_triggers(&state.db, &id, body).await?;
    state.notify_scheduled_tasks();
    Ok(StatusCode::NO_CONTENT)
}

async fn start_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    match emby_db::repo::tasks::dispatch_by_id(&state.inner, &id).await? {
        emby_db::repo::tasks::StartTaskResult::NotFound => Err(AppError::PlainText {
            status: StatusCode::NOT_FOUND,
            message: "Task not found".into(),
        }),
        emby_db::repo::tasks::StartTaskResult::NotIdle => Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Cannot run a Task unless it is in the Idle state.".into(),
        }),
        emby_db::repo::tasks::StartTaskResult::Started => Ok(StatusCode::NO_CONTENT),
    }
}

async fn stop_task(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    match emby_db::repo::tasks::request_cancel(&state.db, &id).await? {
        emby_db::repo::tasks::CancelTaskResult::CancelRequested(key) => {
            state.cancel_running_task(&key);
        }
        emby_db::repo::tasks::CancelTaskResult::NotFound => {
            return Err(AppError::PlainText {
                status: StatusCode::NOT_FOUND,
                message: "Task not found".into(),
            });
        }
        emby_db::repo::tasks::CancelTaskResult::NotRunning => {}
    }
    Ok(StatusCode::NO_CONTENT)
}

/// GET /System/Logs/{Name}/Lines — 分页读取日志行（符合 openapi.json）
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct LogLinesQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    #[allow(dead_code)]
    sanitize: Option<bool>,
}

async fn scan_log_lines_from_reader<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    log_name: &str,
    start: usize,
    limit: usize,
) -> AppResult<(Vec<String>, i64)> {
    let mut lines = Vec::with_capacity(limit.min(1_024));
    let mut total = 0_usize;
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::with_capacity(512);
    loop {
        buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut buf).await.map_err(|error| {
            AppError::InternalError(format!("Cannot read log file '{log_name}': {error}"))
        })?;
        if bytes_read == 0 {
            break;
        }
        if total >= start && lines.len() < limit {
            let mut slice = buf.as_slice();
            if let Some(without_lf) = slice.strip_suffix(b"\n") {
                slice = without_lf.strip_suffix(b"\r").unwrap_or(without_lf);
            }
            lines.push(String::from_utf8_lossy(slice).into_owned());
        }
        total += 1;
    }
    Ok((lines, total as i64))
}

async fn get_log_lines(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    axum::extract::Path(name): axum::extract::Path<String>,
    Query(q): Query<LogLinesQuery>,
) -> AppResult<impl IntoResponse> {
    let file = open_log_file(&state, &auth, &name).await?;
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    // Emby reports the total line count by default but returns no line bodies
    // until the caller explicitly asks for a Limit.
    let limit = q.limit.unwrap_or(0).max(0) as usize;
    let (lines, total) = scan_log_lines_from_reader(file, &name, start, limit).await?;

    Ok(Json(serde_json::json!({
        "Items": lines,
        "TotalRecordCount": total
    })))
}

/// GET /System/ReleaseNotes
async fn get_release_notes(Extension(_auth): Extension<AuthenticatedUser>) -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

/// GET /System/ReleaseNotes/Versions
async fn get_release_notes_versions(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    // A standalone Linlang installation has no Emby update feed.  Expose the
    // running compatible release using the exact PackageVersionInfo fields
    // returned by Emby instead of inventing a historical release record.
    Json(json!([{
        "name": linlang_version(),
        "versionStr": linlang_version(),
        "classification": "Release",
    }]))
}

fn endpoint_info(client_ip: Option<IpAddr>, local_networks: &[String]) -> Value {
    let is_local = client_ip.is_some_and(|ip| ip.is_loopback());
    let is_in_network = is_in_endpoint_network(client_ip, local_networks);

    // `Net.EndPointInfo` deliberately contains only these two booleans.
    json!({
        "IsLocal": is_local,
        "IsInNetwork": is_in_network,
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct AvailableLibraryOptionsQuery {
    library_content_type: Option<String>,
}

/// GET /Libraries/AvailableOptions — 返回媒体库可用的刮削源、图片源等选项
async fn get_available_library_options(
    Extension(_auth): Extension<AuthenticatedUser>,
    Query(q): Query<AvailableLibraryOptionsQuery>,
) -> impl IntoResponse {
    let content_type = q.library_content_type.unwrap_or_else(|| "movies".into());
    let type_options = available_type_options_for_content_type(&content_type);
    let default_library_options = default_library_options(&content_type);

    Json(serde_json::json!({
        "MetadataSavers": [
            { "Name": "Nfo", "DefaultEnabled": false, "Features": [] }
        ],
        "MetadataReaders": [
            { "Name": "Nfo", "DefaultEnabled": true, "Features": ["Collections"] }
        ],
        "SubtitleFetchers": [
            { "Name": "Open Subtitles", "DefaultEnabled": true, "Features": ["RequiredSetup"] }
        ],
        "LyricsFetchers": [],
        "TypeOptions": type_options,
        "DefaultLibraryOptions": default_library_options
    }))
}

fn available_type_options_for_content_type(content_type: &str) -> Vec<serde_json::Value> {
    if content_type.eq_ignore_ascii_case("tvshows") {
        vec![
            available_type_option(
                "Series",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec!["Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb"],
                default_image_options(false),
            ),
            available_type_option(
                "Season",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("Bangumi", false, vec![]),
                ],
                vec!["Primary", "Banner", "Backdrop", "Thumb"],
                vec![
                    serde_json::json!({ "Type": "Backdrop", "Limit": 0, "MinWidth": 1280 }),
                    serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
                    serde_json::json!({ "Type": "Banner", "Limit": 0, "MinWidth": 0 }),
                    serde_json::json!({ "Type": "Thumb", "Limit": 0, "MinWidth": 0 }),
                ],
            ),
            available_type_option(
                "Episode",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("Bangumi", false, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                    provider("Unified IntroDb", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                    provider("Image Capture", true, vec![]),
                ],
                vec!["Primary"],
                vec![
                    serde_json::json!({ "Type": "Backdrop", "Limit": 0, "MinWidth": 1280 }),
                    serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
                ],
            ),
        ]
    } else {
        vec![available_type_option(
            "Movie",
            vec![
                provider("TheMovieDb", true, vec!["Adult", "Collections"]),
                provider("Bangumi", false, vec![]),
                provider("The Open Movie Database", false, vec![]),
                provider("TheTVDB", false, vec![]),
                provider("Unified IntroDb", false, vec![]),
            ],
            vec![
                provider("TheTVDB", false, vec![]),
                provider("TheMovieDb", true, vec![]),
                provider("FanArt", false, vec![]),
                provider("Bangumi", false, vec![]),
                provider("The Open Movie Database", false, vec![]),
                provider("Image Capture", false, vec![]),
            ],
            vec![
                "Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb", "Disc",
            ],
            default_image_options(true),
        )]
    }
}

pub use emby_core::library_options::{default_library_options, effective_library_options};

fn provider(name: &str, default_enabled: bool, features: Vec<&str>) -> serde_json::Value {
    serde_json::json!({
        "Name": name,
        "DefaultEnabled": default_enabled,
        "Features": features
    })
}

fn available_type_option(
    item_type: &str,
    metadata_fetchers: Vec<serde_json::Value>,
    mut image_fetchers: Vec<serde_json::Value>,
    supported_images: Vec<&str>,
    default_image_options: Vec<serde_json::Value>,
) -> serde_json::Value {
    if matches!(item_type, "Movie" | "Series" | "Season" | "Episode") {
        image_fetchers.push(provider("Posterizarr", false, vec![]));
    }
    serde_json::json!({
        "Type": item_type,
        "MetadataFetchers": metadata_fetchers,
        "ImageFetchers": image_fetchers,
        "SupportedImageTypes": supported_images,
        "DefaultImageOptions": default_image_options,
    })
}

fn default_image_options(include_disc: bool) -> Vec<serde_json::Value> {
    let mut options = vec![
        serde_json::json!({ "Type": "Backdrop", "Limit": 1, "MinWidth": 1280 }),
        serde_json::json!({ "Type": "Art", "Limit": 0, "MinWidth": 0 }),
    ];
    if include_disc {
        options.push(serde_json::json!({ "Type": "Disc", "Limit": 0, "MinWidth": 0 }));
    }
    options.extend([
        serde_json::json!({ "Type": "Primary", "Limit": 1, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Banner", "Limit": 0, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Thumb", "Limit": 1, "MinWidth": 0 }),
        serde_json::json!({ "Type": "Logo", "Limit": 1, "MinWidth": 0 }),
    ]);
    options
}

#[cfg(test)]
mod tests {
    use super::{
        available_type_options_for_content_type, config_section_defaults,
        config_section_setting_key, config_value_matches_default, default_library_options,
        effective_library_options, endpoint_info, normalize_mac_address,
        resolve_client_ip_with_networks, resolved_hardware_acceleration_setting,
        scan_log_lines_from_reader, server_feature_denied_message, stage_bounded_i64,
    };
    use crate::routes::access::resolve_client_ip;
    use axum::http::{HeaderMap, HeaderValue};
    use emby_core::error::AppError;
    use serde_json::json;
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn effective_library_options_hydrates_legacy_partial_options() {
        let options =
            effective_library_options(&json!({ "EnableRealtimeMonitor": false }), "movies");

        assert_eq!(options["EnableRealtimeMonitor"], false);
        assert_eq!(options["TypeOptions"][0]["Type"], "Movie");
        assert_eq!(
            options["TypeOptions"][0]["ImageFetchers"],
            json!(["TheMovieDb"])
        );
    }

    #[test]
    fn default_library_options_match_emby_empty_image_rule() {
        let options = default_library_options("tvshows");

        assert_eq!(options["PreferredMetadataLanguage"], json!("zh-CN"));
        assert_eq!(options["TypeOptions"][0]["ImageOptions"], json!([]));
        assert_eq!(
            options["TypeOptions"][2]["ImageFetchers"],
            json!(["TheMovieDb", "Image Capture"])
        );
    }

    #[test]
    fn hardware_acceleration_setting_resolves_explicit_and_legacy_values() {
        assert_eq!(
            resolved_hardware_acceleration_setting(&HashMap::new()),
            "none"
        );
        assert_eq!(
            resolved_hardware_acceleration_setting(&HashMap::from([(
                "configuration_section_Encoding_EnableHardwareEncoding".into(),
                "true".into()
            )])),
            "auto"
        );
        assert_eq!(
            resolved_hardware_acceleration_setting(&HashMap::from([
                ("hardware_acceleration".into(), "vaapi".into()),
                (
                    "configuration_section_Encoding_EnableHardwareEncoding".into(),
                    "false".into()
                )
            ])),
            "vaapi"
        );
    }

    #[test]
    fn bounded_settings_stage_only_valid_integers() {
        let mut updates = Vec::new();
        for body in [json!({}), json!({"Limit": "10"}), json!({"Limit": 1.5})] {
            assert!(matches!(
                stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
                Ok(None)
            ));
        }
        for value in [0, 91] {
            let body = json!({"Limit": value});
            assert!(matches!(
                stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
                Err(AppError::ValidationError(message))
                    if message == "Limit must be between 1 and 90"
            ));
        }
        assert!(updates.is_empty());
        for value in [1_i64, 90] {
            let body = json!({"Limit": value});
            assert!(matches!(
                stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
                Ok(Some(staged)) if staged == value
            ));
        }
        assert_eq!(
            updates,
            vec![
                ("limit", Some("1".to_string())),
                ("limit", Some("90".to_string())),
            ]
        );
    }

    #[test]
    fn configuration_sections_expose_only_known_emby_sections_and_types() {
        let metadata = config_section_defaults("Metadata").unwrap();
        let encoding = config_section_defaults("Encoding").unwrap();

        assert_eq!(metadata["UseFileCreationTimeForDateAdded"], true);
        assert_eq!(encoding["CodecConfigurations"], json!([]));
        assert_eq!(encoding["EnableHardwareEncoding"], false);
        assert!(config_section_defaults("Playback").is_none());
        assert!(config_value_matches_default(
            &encoding["H264Crf"],
            &json!(18)
        ));
        assert!(!config_value_matches_default(
            &encoding["H264Crf"],
            &json!("18")
        ));
        assert_eq!(
            config_section_setting_key("Encoding", "H264Crf"),
            "configuration_section_Encoding_H264Crf"
        );
    }

    #[test]
    fn endpoint_info_uses_exact_emby_shape_and_connection_scope() {
        let loopback = endpoint_info(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), &[]);
        assert_eq!(loopback, json!({ "IsLocal": true, "IsInNetwork": true }));

        let remote = endpoint_info(Some("8.8.8.8".parse().unwrap()), &[]);
        assert_eq!(remote, json!({ "IsLocal": false, "IsInNetwork": false }));

        let configured = endpoint_info(
            Some("203.0.113.12".parse().unwrap()),
            &["203.0.113.0/24".into()],
        );
        assert_eq!(configured, json!({ "IsLocal": false, "IsInNetwork": true }));
    }

    #[test]
    fn endpoint_info_preserves_address_family() -> Result<(), std::net::AddrParseError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("::ffff:127.0.0.1"),
        );
        let peer = Some("::ffff:203.0.113.9".parse()?);
        let mapped_subnet = ["::ffff:203.0.113.0/120".into()];
        assert_eq!(resolve_client_ip(&headers, peer, true), peer);
        let forwarded = resolve_client_ip_with_networks(&headers, peer, true, &mapped_subnet);
        let mapped = resolve_client_ip(&headers, peer, false);
        let ipv4 = Some("203.0.113.9".parse()?);
        let mapped_host = ["::ffff:203.0.113.9".into()];
        let outside = json!({ "IsLocal": false, "IsInNetwork": false });
        let inside = json!({ "IsLocal": false, "IsInNetwork": true });

        assert_eq!(forwarded, Some("::ffff:127.0.0.1".parse()?));
        assert_eq!(endpoint_info(forwarded, &[]), outside);
        assert_eq!(endpoint_info(ipv4, &mapped_subnet), outside);
        assert_eq!(endpoint_info(mapped, &mapped_subnet), inside);
        assert_eq!(endpoint_info(mapped, &["::/0".into()]), inside);
        assert_eq!(endpoint_info(mapped, &["203.0.113.0/24".into()]), outside);
        assert_eq!(endpoint_info(mapped, &mapped_host), inside);
        assert_eq!(endpoint_info(ipv4, &mapped_host), outside);
        Ok(())
    }

    #[test]
    fn server_feature_denial_matches_emby_plain_text_wording() {
        assert_eq!(
            server_feature_denied_message("compat-user", "ManageServer"),
            "User compat-user does not have access to ManageServer feature."
        );
    }

    #[test]
    fn wake_on_lan_mac_addresses_match_emby_normalization() {
        assert_eq!(
            normalize_mac_address("a8:5e:45:10:2b:3c"),
            Some("A85E45102B3C".into())
        );
        assert_eq!(
            normalize_mac_address(" A8-5E-45-10-2B-3C\\n"),
            Some("A85E45102B3C".into())
        );
        assert_eq!(normalize_mac_address("00:00:00:00:00:00"), None);
        assert_eq!(normalize_mac_address("not-a-mac"), None);
    }

    #[test]
    fn available_library_options_expose_bangumi_disabled_by_default() {
        let has_disabled_bangumi = |fetchers: &serde_json::Value| {
            fetchers.as_array().is_some_and(|list| {
                list.iter()
                    .any(|p| p["Name"] == "Bangumi" && p["DefaultEnabled"] == false)
            })
        };

        let tv_types = available_type_options_for_content_type("tvshows");
        assert_eq!(tv_types.len(), 3);
        for (idx, expect_image) in [(0, true), (1, true), (2, false)] {
            assert!(has_disabled_bangumi(&tv_types[idx]["MetadataFetchers"]));
            assert_eq!(
                has_disabled_bangumi(&tv_types[idx]["ImageFetchers"]),
                expect_image
            );
        }

        let movie_types = available_type_options_for_content_type("movies");
        assert_eq!(movie_types.len(), 1);
        assert!(has_disabled_bangumi(&movie_types[0]["MetadataFetchers"]));
        assert!(has_disabled_bangumi(&movie_types[0]["ImageFetchers"]));

        for content_type in ["movies", "tvshows"] {
            assert!(
                !default_library_options(content_type)
                    .to_string()
                    .contains("Bangumi")
            );
        }
    }

    #[tokio::test]
    async fn scan_log_lines_reuses_byte_buffer_and_converts_only_requested_window() {
        let payload = b"line-0\nline-1\r\nline-2\xff\nline-3";
        let (empty, count_only) = scan_log_lines_from_reader(&payload[..], "test.log", 0, 0)
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(count_only, 4);

        let (window, total) = scan_log_lines_from_reader(&payload[..], "test.log", 1, 2)
            .await
            .unwrap();
        assert_eq!(total, 4);
        assert_eq!(
            window,
            vec!["line-1".to_string(), "line-2\u{fffd}".to_string()]
        );

        let (tail, total_tail) = scan_log_lines_from_reader(&payload[..], "test.log", 3, 10)
            .await
            .unwrap();
        assert_eq!(total_tail, 4);
        assert_eq!(tail, vec!["line-3".to_string()]);
    }

    #[test]
    fn linux_os_display_name_includes_kernel_distro_and_point_release() {
        use super::format_linux_os_display_name;
        let trixie = r#"
PRETTY_NAME="Debian GNU/Linux 13 (trixie)"
NAME="Debian GNU/Linux"
VERSION_ID="13"
DEBIAN_VERSION_FULL=13.8
ID=debian
"#;
        assert_eq!(
            format_linux_os_display_name(Some(trixie), None, Some("6.18.15\n")),
            "Linux 6.18.15 · Debian GNU/Linux 13.8 (trixie)"
        );

        let ubuntu = r#"
PRETTY_NAME="Ubuntu 24.04.2 LTS"
NAME="Ubuntu"
VERSION_ID="24.04"
"#;
        assert_eq!(
            format_linux_os_display_name(Some(ubuntu), None, Some("6.8.0-51-generic")),
            "Linux 6.8.0-51-generic · Ubuntu 24.04.2 LTS"
        );

        assert_eq!(
            format_linux_os_display_name(None, None, Some("6.12.1")),
            "Linux 6.12.1"
        );
        assert_eq!(format_linux_os_display_name(None, None, None), "Linux");
    }

    #[tokio::test]
    async fn live_operating_system_display_name_is_never_unix() {
        assert!(
            !super::operating_system_display_name()
                .await
                .eq_ignore_ascii_case("Unix")
        );
    }
}
