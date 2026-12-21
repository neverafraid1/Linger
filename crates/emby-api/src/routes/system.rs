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
    error::{AppError, AppResult},
    linger_version,
    state::{FsEvent, FsEventKind, non_empty_config_value},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::library::emby_date;
use crate::state::{ApiState, ServerControl, normalize_log_level};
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
        .route("/System/Restart", post(restart_server))
        .route("/System/Shutdown", post(shutdown_server))
        .route("/System/Endpoint", get(get_endpoint_info))
        .route("/System/WakeOnLanInfo", get(get_wol_info))
        .route(
            "/Linger/MetadataProviders",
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

fn operating_system_display_name() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Unix",
        "macos" => "MacOS",
        "windows" => "Windows",
        other => other,
    }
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
    fallback: Option<String>,
) -> Option<String> {
    non_empty_config_value(settings.get(key).cloned()).or_else(|| non_empty_config_value(fallback))
}

#[derive(Debug, PartialEq, Eq)]
struct ProviderCredentialStatus {
    effective: Option<String>,
    override_configured: bool,
    using_application_default: bool,
}

fn provider_credential_status(
    settings: &std::collections::HashMap<String, String>,
    key: &str,
    application_default: Option<String>,
) -> ProviderCredentialStatus {
    let user_override = non_empty_config_value(settings.get(key).cloned());
    let application_default = non_empty_config_value(application_default);
    ProviderCredentialStatus {
        effective: user_override
            .clone()
            .or_else(|| application_default.clone()),
        override_configured: user_override.is_some(),
        using_application_default: user_override.is_none() && application_default.is_some(),
    }
}

fn masked_secret(secret: &Option<String>) -> Option<&'static str> {
    secret.as_ref().map(|_| "********")
}

async fn build_system_info(state: &ApiState) -> Value {
    let wake_on_lan_info = collect_wake_on_lan_info().await;
    json!({
        "SystemUpdateLevel": "Release",
        "OperatingSystemDisplayName": operating_system_display_name(),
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
        "ServerName": state.config.server_name.clone(),
        "Version": linger_version(),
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
        .unwrap_or_else(|| state.config.server_name.clone());
    Json(json!({
        "LocalAddresses": [],
        "RemoteAddresses": [],
        "ServerName": server_name,
        "Version": linger_version(),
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
                || name.starts_with("lingerserver.log."))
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

/// GET /System/Logs/{Name} — 返回日志文件内容（纯文本）
async fn get_log_by_name(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let safe_name = validate_log_name(&name)?;
    let log_path = state.config.data_dir.join("logs").join(safe_name);
    match tokio::fs::File::open(&log_path).await {
        Ok(file) => Ok(axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from_stream(ReaderStream::new(file)))
            .unwrap()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(AppError::NotFound(
            format!("Log file '{safe_name}' not found"),
        )),
        Err(error) => Err(AppError::InternalError(format!(
            "Cannot read log file '{safe_name}': {error}"
        ))),
    }
}

/// Streams appended log lines after the client has loaded its initial history.
/// This keeps the management UI from repeatedly downloading the full tail.
async fn stream_log_lines(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(name): Path<String>,
) -> AppResult<Response> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let safe_name = validate_log_name(&name)?.to_owned();
    let log_path = state.config.data_dir.join("logs").join(safe_name);
    let initial_offset = tokio::fs::metadata(&log_path)
        .await
        .map(|metadata| metadata.len())
        .map_err(|error| {
            AppError::InternalError(format!("Cannot inspect log file '{name}': {error}"))
        })?;

    Ok(ws
        .on_upgrade(move |socket| stream_log_file(socket, log_path, initial_offset))
        .into_response())
}

async fn stream_log_file(mut socket: WebSocket, log_path: std::path::PathBuf, mut offset: u64) {
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    let mut pending_line = Vec::new();
    interval.tick().await;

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
            _ = interval.tick() => {
                let length = match tokio::fs::metadata(&log_path).await {
                    Ok(metadata) => metadata.len(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        tracing::warn!(path = %log_path.display(), %error, "Cannot inspect streamed log file");
                        continue;
                    }
                };
                if length < offset {
                    offset = 0;
                }
                if length == offset {
                    continue;
                }

                let mut file = match tokio::fs::File::open(&log_path).await {
                    Ok(file) => file,
                    Err(error) => {
                        tracing::warn!(path = %log_path.display(), %error, "Cannot open streamed log file");
                        continue;
                    }
                };
                if let Err(error) = file.seek(std::io::SeekFrom::Start(offset)).await {
                    tracing::warn!(
                        path = %log_path.display(),
                        offset,
                        %error,
                        "Cannot seek streamed log file"
                    );
                    continue;
                }
                let max_bytes = (length - offset).min(MAX_STREAMED_LOG_BATCH_BYTES);
                let mut bytes = Vec::with_capacity(max_bytes as usize);
                if let Err(error) = file.take(max_bytes).read_to_end(&mut bytes).await {
                    tracing::warn!(
                        path = %log_path.display(),
                        offset,
                        %error,
                        "Cannot read streamed log file"
                    );
                    continue;
                }
                if bytes.is_empty() {
                    continue;
                }
                offset += bytes.len() as u64;
                pending_line.extend_from_slice(&bytes);
                // Keep a line split across batches intact. A malformed or
                // newline-free log entry is still bounded and delivered as a
                // single line instead of retaining unbounded memory.
                let message_bytes: Vec<u8> = match pending_line.iter().rposition(|byte| *byte == b'\n') {
                    Some(last_newline) => pending_line.drain(..=last_newline).collect(),
                    None if pending_line.len() >= MAX_STREAMED_LOG_BATCH_BYTES as usize => {
                        std::mem::take(&mut pending_line)
                    }
                    None => continue,
                };
                let lines: Vec<String> = String::from_utf8_lossy(&message_bytes)
                    .lines()
                    .map(ToOwned::to_owned)
                    .collect();
                if lines.is_empty() {
                    continue;
                }
                let payload = json!({
                    "MessageType": "LogLines",
                    "Data": { "Lines": lines },
                });
                let Ok(payload) = serde_json::to_string(&payload) else {
                    continue;
                };
                if socket.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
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
    let name = q.name.unwrap_or_else(|| "lingerserver.log".into());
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
        return Ok(value.and_hms_opt(0, 0, 0).unwrap().and_utc());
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
            return Ok(value.and_hms_opt(0, 0, 0).unwrap().and_utc());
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
            if let Some(item_id) = r.item_public_id {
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

async fn restart_server(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    if !state.request_server_control(ServerControl::Restart) {
        return Err(AppError::PlainText {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Server process control is unavailable.".into(),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn shutdown_server(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    if !state.request_server_control(ServerControl::Shutdown) {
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
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let peer_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    let is_behind_proxy = settings
        .get("is_behind_proxy")
        .is_some_and(|value| value == "true");
    let client_ip = endpoint_client_ip(&headers, peer_ip, is_behind_proxy);
    let local_networks = configured_local_networks(&settings);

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

async fn require_server_feature(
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
        .unwrap_or_else(|| state.config.server_name.clone());
    let metadata_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let metadata_country = rt
        .metadata_country_code
        .clone()
        .unwrap_or_else(|| "US".into());
    drop(rt);

    // 从数据库读取其他持久化配置
    let db_settings = emby_db::repo::settings::get_all(&state.db).await?;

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
            state.config.max_concurrent_transcodes.clamp(1, 64) as i64,
        ),
        // Keep this in the same persisted setting used by Emby's Encoding
        // configuration section, so either compatible client controls the
        // exact switch the playback route reads.
        "EnableHardwareEncoding": bool_setting(
            "configuration_section_Encoding_EnableHardwareEncoding",
            false,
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
        "IsStartupWizardCompleted": true
    })))
}

async fn get_metadata_provider_settings(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let settings = emby_db::repo::settings::get_all(&state.db).await?;
    let tmdb =
        provider_credential_status(&settings, "tmdb_api_key", state.config.tmdb_api_key.clone());
    let tvdb =
        provider_credential_status(&settings, "tvdb_api_key", state.config.tvdb_api_key.clone());
    let fanart = provider_credential_status(
        &settings,
        "fanart_api_key",
        state.config.fanart_api_key.clone(),
    );
    let opensubtitles = configured_secret(
        &settings,
        "opensubtitles_api_key",
        state.config.opensubtitles_api_key.clone(),
    );
    let opensubtitles_password = configured_secret(
        &settings,
        "opensubtitles_password",
        state.config.opensubtitles_password.clone(),
    );
    let opensubtitles_username = non_empty_config_value(
        settings
            .get("opensubtitles_username")
            .cloned()
            .or_else(|| state.config.opensubtitles_username.clone()),
    );
    let configured_username = opensubtitles_username.is_some();
    Ok(Json(json!({
        "TmdbApiKey": masked_secret(&tmdb.effective),
        "TmdbApiKeyConfigured": tmdb.effective.is_some(),
        "TmdbApiKeyOverrideConfigured": tmdb.override_configured,
        "TmdbUsingApplicationDefault": tmdb.using_application_default,
        "TvdbApiKey": masked_secret(&tvdb.effective),
        "TvdbApiKeyConfigured": tvdb.effective.is_some(),
        "TvdbApiKeyOverrideConfigured": tvdb.override_configured,
        "TvdbUsingApplicationDefault": tvdb.using_application_default,
        "FanartApiKey": masked_secret(&fanart.effective),
        "FanartApiKeyConfigured": fanart.effective.is_some(),
        "FanartApiKeyOverrideConfigured": fanart.override_configured,
        "FanartUsingApplicationDefault": fanart.using_application_default,
        "OpenSubtitlesApiKey": masked_secret(&opensubtitles),
        "OpenSubtitlesApiKeyConfigured": opensubtitles.is_some(),
        "OpenSubtitlesUsername": opensubtitles_username.unwrap_or_default(),
        "OpenSubtitlesUsernameConfigured": configured_username,
        "OpenSubtitlesPassword": masked_secret(&opensubtitles_password),
        "OpenSubtitlesPasswordConfigured": opensubtitles_password.is_some(),
        "HttpProxy": settings.get("http_proxy").cloned().unwrap_or_default(),
    })))
}

async fn update_configuration(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;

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

    if let Some(max_concurrent_transcodes) =
        body.get("MaxConcurrentTranscodes").and_then(Value::as_i64)
    {
        if !(1..=64).contains(&max_concurrent_transcodes) {
            return Err(AppError::ValidationError(
                "MaxConcurrentTranscodes must be between 1 and 64".into(),
            ));
        }
        db_updates.push((
            "max_concurrent_transcodes",
            Some(max_concurrent_transcodes.to_string()),
        ));
    }

    if let Some(retention_days) = body
        .get("LogFileRetentionDays")
        .and_then(|value| value.as_i64())
    {
        if !(1..=90).contains(&retention_days) {
            return Err(AppError::ValidationError(
                "LogFileRetentionDays must be between 1 and 90".into(),
            ));
        }
        db_updates.push(("log_file_retention_days", Some(retention_days.to_string())));
    }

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

    save_str!("ui_culture", "UICulture");
    save_str!("login_disclaimer", "LoginDisclaimer");
    save_str!("custom_css", "CustomCss");
    save_str!("cache_path", "CachePath");
    save_str!("proxy_header_mode", "ProxyHeaderMode");
    save_str!("preferred_metadata_language", "PreferredMetadataLanguage");
    save_str!("metadata_country_code", "MetadataCountryCode");
    save_bool!("enable_remote_access", "EnableRemoteAccess");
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
    save_bool!(
        "configuration_section_Encoding_EnableHardwareEncoding",
        "EnableHardwareEncoding"
    );
    save_arr!("local_network_subnets", "LocalNetworkSubnets");
    save_arr!("local_network_addresses", "LocalNetworkAddresses");
    save_arr!("remote_ip_filter", "RemoteIPFilter");
    save_arr!("sort_remove_words", "SortRemoveWords");

    // TMDB/TVDB/fanart/OpenSubtitles key — 非脱敏值才更新；空值表示清除数据库覆盖项。
    let tmdb_update = body
        .get("TmdbApiKey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|key| !key.contains("***"))
        .map(|key| {
            if key.is_empty() {
                db_updates.push(("tmdb_api_key", None));
                None
            } else {
                db_updates.push(("tmdb_api_key", Some(key.to_string())));
                Some(key.to_string())
            }
        });
    let tvdb_update = body
        .get("TvdbApiKey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|key| !key.contains("***"))
        .map(|key| {
            if key.is_empty() {
                db_updates.push(("tvdb_api_key", None));
                None
            } else {
                db_updates.push(("tvdb_api_key", Some(key.to_string())));
                Some(key.to_string())
            }
        });
    let fanart_update = body
        .get("FanartApiKey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|key| !key.contains("***"))
        .map(|key| {
            if key.is_empty() {
                db_updates.push(("fanart_api_key", None));
                None
            } else {
                db_updates.push(("fanart_api_key", Some(key.to_string())));
                Some(key.to_string())
            }
        });
    let opensubtitles_key_update = body
        .get("OpenSubtitlesApiKey")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|key| !key.contains("***"))
        .map(|key| {
            if key.is_empty() {
                db_updates.push(("opensubtitles_api_key", None));
                non_empty_config_value(state.config.opensubtitles_api_key.clone())
            } else {
                db_updates.push(("opensubtitles_api_key", Some(key.to_string())));
                Some(key.to_string())
            }
        });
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
    let opensubtitles_password_update = body
        .get("OpenSubtitlesPassword")
        .and_then(|v| v.as_str())
        .filter(|password| !password.is_empty() && !password.contains("***"))
        .map(|password| {
            db_updates.push(("opensubtitles_password", Some(password.to_string())));
            password.to_string()
        });

    // 2. 单事务提交所有持久化配置
    let batch_refs: Vec<(&str, Option<&str>)> = db_updates
        .iter()
        .map(|(key, value)| (*key, value.as_deref()))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &batch_refs).await?;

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
        if let Some(value) = opensubtitles_key_update {
            rt.opensubtitles_api_key = value;
            tracing::info!("OpenSubtitles API key updated via admin UI");
        }
        if let Some(value) = opensubtitles_username_update {
            rt.opensubtitles_username = value;
        }
        if let Some(value) = opensubtitles_password_update {
            rt.opensubtitles_password = Some(value);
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
            "EnableSubtitleExtraction": true,
            "EnableOnTheFlyAttachmentExtraction": true,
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
        let Ok(stored) = serde_json::from_str::<Value>(raw) else {
            continue;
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
    for (field, value) in body {
        let Some(default) = default_fields.get(field) else {
            continue;
        };
        if !config_value_matches_default(default, value) {
            return Err(AppError::ValidationError(format!(
                "Invalid value for configuration field {field}"
            )));
        }
        let encoded = serde_json::to_string(value)
            .map_err(|error| AppError::InternalError(error.to_string()))?;
        updates.push((config_section_setting_key(&key, field), encoded));
    }
    let refs: Vec<(&str, Option<&str>)> = updates
        .iter()
        .map(|(setting_key, encoded)| (setting_key.as_str(), Some(encoded.as_str())))
        .collect();
    emby_db::repo::settings::apply_batch(&state.db, &refs).await?;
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
    emby_db::repo::tasks::ensure_builtin_tasks(&state.db).await?;
    match emby_db::repo::tasks::start(&state.db, &id).await? {
        emby_db::repo::tasks::StartTaskResult::NotFound => {
            return Err(AppError::PlainText {
                status: StatusCode::NOT_FOUND,
                message: "Task not found".into(),
            });
        }
        emby_db::repo::tasks::StartTaskResult::NotIdle => {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Cannot run a Task unless it is in the Idle state.".into(),
            });
        }
        emby_db::repo::tasks::StartTaskResult::Started => {}
    }
    let task = emby_db::repo::tasks::get_by_id(&state.db, &id)
        .await?
        .ok_or_else(|| AppError::InternalError("Scheduled task disappeared after start".into()))?;
    state
        .fs_event_tx
        .send(FsEvent {
            library_id: None,
            path: std::path::PathBuf::from("/"),
            kind: FsEventKind::RunScheduledTask { key: task.key },
        })
        .await
        .map_err(|_| AppError::InternalError("Scheduled task worker is unavailable".into()))?;
    Ok(StatusCode::NO_CONTENT)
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

async fn get_log_lines(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    axum::extract::Path(name): axum::extract::Path<String>,
    Query(q): Query<LogLinesQuery>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let safe_name = validate_log_name(&name)?;
    let log_path = state.config.data_dir.join("logs").join(safe_name);

    let file = match tokio::fs::File::open(&log_path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::NotFound(format!(
                "Log file '{safe_name}' not found"
            )));
        }
        Err(error) => {
            return Err(AppError::InternalError(format!(
                "Cannot read log file '{safe_name}': {error}"
            )));
        }
    };

    let start = q.start_index.unwrap_or(0).max(0) as usize;
    // Emby reports the total line count by default but returns no line bodies
    // until the caller explicitly asks for a Limit.
    let limit = q.limit.unwrap_or(0).max(0) as usize;
    let mut lines = Vec::with_capacity(limit.min(1_024));
    let mut total = 0_i64;
    let mut reader = BufReader::new(file).lines();
    while let Some(line) = reader.next_line().await.map_err(|error| {
        AppError::InternalError(format!("Cannot read log file '{safe_name}': {error}"))
    })? {
        if total >= start as i64 && lines.len() < limit {
            lines.push(line);
        }
        total += 1;
    }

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
    // A standalone Linger installation has no Emby update feed.  Expose the
    // running compatible release using the exact PackageVersionInfo fields
    // returned by Emby instead of inventing a historical release record.
    Json(json!([{
        "name": linger_version(),
        "versionStr": linger_version(),
        "classification": "Release",
    }]))
}

fn endpoint_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    is_behind_proxy: bool,
) -> Option<IpAddr> {
    if is_behind_proxy {
        for header_name in ["X-Forwarded-For", "X-Real-IP", "X-Client-IP"] {
            if let Some(ip) = headers
                .get(header_name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(',').next())
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
            {
                return Some(ip);
            }
        }
    }
    peer_ip
}

fn configured_local_networks(settings: &std::collections::HashMap<String, String>) -> Vec<String> {
    ["local_network_addresses", "local_network_subnets"]
        .into_iter()
        .filter_map(|key| settings.get(key))
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn endpoint_info(client_ip: Option<IpAddr>, local_networks: &[String]) -> Value {
    let is_local = client_ip.is_some_and(|ip| ip.is_loopback());
    let is_in_network = client_ip.is_some_and(|ip| {
        is_local_network_address(ip)
            || local_networks
                .iter()
                .any(|network| ip_matches_network(ip, network))
    });

    // `Net.EndPointInfo` deliberately contains only these two booleans.
    json!({
        "IsLocal": is_local,
        "IsInNetwork": is_in_network,
    })
}

fn is_local_network_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn ip_matches_network(ip: IpAddr, configured: &str) -> bool {
    let (network, prefix) = configured.split_once('/').unwrap_or((configured, ""));
    let Ok(network) = network.trim().parse::<IpAddr>() else {
        return false;
    };

    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(network)) => {
            if prefix.is_empty() {
                return ip == network;
            }
            let Ok(prefix) = prefix.parse::<u32>() else {
                return false;
            };
            if prefix > 32 {
                return false;
            }
            if prefix == 0 {
                return true;
            }
            u32::from(ip) >> (32 - prefix) == u32::from(network) >> (32 - prefix)
        }
        (IpAddr::V6(ip), IpAddr::V6(network)) => {
            if prefix.is_empty() {
                return ip == network;
            }
            let Ok(prefix) = prefix.parse::<u32>() else {
                return false;
            };
            if prefix > 128 {
                return false;
            }
            if prefix == 0 {
                return true;
            }
            let ip = u128::from_be_bytes(ip.octets());
            let network = u128::from_be_bytes(network.octets());
            ip >> (128 - prefix) == network >> (128 - prefix)
        }
        _ => false,
    }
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
    let is_tv = content_type.eq_ignore_ascii_case("tvshows");
    let type_options = if is_tv {
        vec![
            available_type_option(
                "Series",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
                    provider("The Open Movie Database", false, vec![]),
                ],
                vec!["Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb"],
                default_image_options(false, true),
            ),
            available_type_option(
                "Season",
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("TheMovieDb", true, vec!["Adult"]),
                ],
                vec![
                    provider("TheTVDB", false, vec![]),
                    provider("FanArt", false, vec![]),
                    provider("TheMovieDb", true, vec![]),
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
                provider("The Open Movie Database", false, vec![]),
                provider("TheTVDB", false, vec![]),
                provider("Unified IntroDb", false, vec![]),
            ],
            vec![
                provider("TheTVDB", false, vec![]),
                provider("TheMovieDb", true, vec![]),
                provider("FanArt", false, vec![]),
                provider("The Open Movie Database", false, vec![]),
                provider("Image Capture", false, vec![]),
            ],
            vec![
                "Primary", "Banner", "Backdrop", "Logo", "Art", "Thumb", "Disc",
            ],
            default_image_options(true, true),
        )]
    };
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

/// Emby's baseline options supplied to a newly created video library.
///
/// Clients may omit `LibraryOptions` when creating a virtual folder, but the
/// server must still persist the same defaults returned by AvailableOptions.
pub fn default_library_options(content_type: &str) -> Value {
    let is_tv = content_type.eq_ignore_ascii_case("tvshows");
    let default_type_options = if is_tv {
        vec![
            default_type_option("Series", vec!["TheMovieDb"], vec!["TheMovieDb"]),
            default_type_option("Season", vec!["TheMovieDb"], vec!["TheMovieDb"]),
            default_type_option(
                "Episode",
                vec!["TheMovieDb"],
                vec!["TheMovieDb", "Image Capture"],
            ),
        ]
    } else {
        vec![default_type_option(
            "Movie",
            vec!["TheMovieDb"],
            vec!["TheMovieDb"],
        )]
    };

    json!({
        "EnableArchiveMediaFiles": false,
        "EnablePhotos": true,
        "EnableRealtimeMonitor": true,
        "EnableMarkerDetection": false,
        "EnableMarkerDetectionDuringLibraryScan": false,
        "IntroDetectionFingerprintLength": 10,
        "EnableChapterImageExtraction": false,
        "ExtractChapterImagesDuringLibraryScan": false,
        "DownloadImagesInAdvance": false,
        "CacheImages": false,
        "ExcludeFromSearch": false,
        "EnablePlexIgnore": false,
        "PathInfos": [],
        "IgnoreHiddenFiles": false,
        "IgnoreFileExtensions": [],
        "SaveLocalMetadata": false,
        "SaveMetadataHidden": false,
        "SaveLocalThumbnailSets": false,
        "ImportPlaylists": true,
        "EnableAutomaticSeriesGrouping": true,
        "ShareEmbeddedMusicAlbumImages": true,
        "EnableEmbeddedTitles": false,
        "EnableAudioResume": false,
        "AutoGenerateChapters": true,
        "MergeTopLevelFolders": false,
        "AutoGenerateChapterIntervalMinutes": 5,
        "AutomaticRefreshIntervalDays": 0,
        "PlaceholderMetadataRefreshIntervalDays": 0,
        "PreferredMetadataLanguage": "zh-CN",
        "ContentType": content_type,
        "MetadataSavers": [],
        "DisabledLocalMetadataReaders": [],
        "DisabledLyricsFetchers": [],
        "SaveLyricsWithMedia": true,
        "LyricsDownloadMaxAgeDays": 180,
        "LyricsFetcherOrder": [],
        "LyricsDownloadLanguages": [],
        "DisabledSubtitleFetchers": ["Open Subtitles"],
        "SubtitleFetcherOrder": [],
        "SkipSubtitlesIfEmbeddedSubtitlesPresent": false,
        "SkipSubtitlesIfAudioTrackMatches": false,
        "SubtitleDownloadLanguages": [],
        "SubtitleDownloadMaxAgeDays": 180,
        "RequirePerfectSubtitleMatch": true,
        "SaveSubtitlesWithMedia": true,
        "ForcedSubtitlesOnly": false,
        "HearingImpairedSubtitlesOnly": false,
        "TypeOptions": default_type_options,
        "CollapseSingleItemFolders": false,
        "ForceCollapseSingleItemFolders": false,
        "EnableAdultMetadata": false,
        "ImportCollections": false,
        "EnableMultiVersionByFiles": true,
        "EnableMultiVersionByMetadata": true,
        "EnableMultiPartItems": true,
        "MinCollectionItems": 2,
        "MinResumePct": 2,
        "MaxResumePct": 90,
        "MinResumeDurationSeconds": 120,
        "ThumbnailImagesIntervalSeconds": -1,
        "SampleIgnoreSize": 314572800
    })
}

/// Fill in defaults for records created by early Linger versions without
/// replacing explicitly saved options, including an empty `TypeOptions` list.
pub fn effective_library_options(options: &Value, content_type: &str) -> Value {
    let mut effective = default_library_options(content_type);
    let Some(configured) = options.as_object() else {
        return effective;
    };
    let Some(target) = effective.as_object_mut() else {
        return effective;
    };
    for (key, value) in configured {
        if key == "TypeOptions" && value.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        target.insert(key.clone(), value.clone());
    }
    effective
}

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
    image_fetchers: Vec<serde_json::Value>,
    supported_images: Vec<&str>,
    default_image_options: Vec<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "Type": item_type,
        "MetadataFetchers": metadata_fetchers,
        "ImageFetchers": image_fetchers,
        "SupportedImageTypes": supported_images,
        "DefaultImageOptions": default_image_options,
    })
}

fn default_type_option(
    item_type: &str,
    metadata_fetchers: Vec<&str>,
    image_fetchers: Vec<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "Type": item_type,
        "MetadataFetchers": metadata_fetchers,
        "MetadataFetcherOrder": [],
        "ImageFetchers": image_fetchers,
        "ImageFetcherOrder": [],
        "ImageOptions": [],
    })
}

fn default_image_options(include_disc: bool, include_logo: bool) -> Vec<serde_json::Value> {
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
    ]);
    if include_logo {
        options.push(serde_json::json!({ "Type": "Logo", "Limit": 1, "MinWidth": 0 }));
    }
    options
}

#[cfg(test)]
mod tests {
    use super::{
        config_section_defaults, config_section_setting_key, config_value_matches_default,
        default_library_options, effective_library_options, endpoint_info, ip_matches_network,
        normalize_mac_address, provider_credential_status, server_feature_denied_message,
    };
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
    fn provider_credential_uses_application_default_without_user_key() {
        let status = provider_credential_status(
            &HashMap::new(),
            "tmdb_api_key",
            Some("application-key".into()),
        );

        assert_eq!(status.effective.as_deref(), Some("application-key"));
        assert!(!status.override_configured);
        assert!(status.using_application_default);
    }

    #[test]
    fn provider_credential_prefers_user_override() {
        let settings = HashMap::from([("tmdb_api_key".into(), "user-key".into())]);
        let status =
            provider_credential_status(&settings, "tmdb_api_key", Some("application-key".into()));

        assert_eq!(status.effective.as_deref(), Some("user-key"));
        assert!(status.override_configured);
        assert!(!status.using_application_default);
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
    fn configured_endpoint_networks_support_exact_and_cidr_addresses() {
        assert!(ip_matches_network(
            "192.168.50.10".parse().unwrap(),
            "192.168.50.0/24"
        ));
        assert!(!ip_matches_network(
            "192.168.51.10".parse().unwrap(),
            "192.168.50.0/24"
        ));
        assert!(ip_matches_network(
            "2001:db8::1".parse().unwrap(),
            "2001:db8::/64"
        ));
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
}
