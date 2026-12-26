use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct LogFilesQuery {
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
pub(super) async fn list_log_files(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_server_feature(&state, &auth, "ManageServer").await?;
    let files = collect_log_files(&state).await?;
    Ok(Json(files))
}

pub(super) async fn query_log_files(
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
pub(super) async fn get_log_by_name(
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
pub(super) async fn stream_log_lines(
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
pub(super) struct LogCompatQuery {
    name: Option<String>,
}

pub(super) async fn get_log_compat(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<LogCompatQuery>,
) -> AppResult<impl IntoResponse> {
    let name = q.name.unwrap_or_else(|| "linlangserver.log".into());
    get_log_by_name(State(state), Extension(auth), axum::extract::Path(name)).await
}

/// GET /System/Logs/{Name}/Lines — 分页读取日志行（符合 openapi.json）
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct LogLinesQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    #[allow(dead_code)]
    sanitize: Option<bool>,
}

pub(super) async fn scan_log_lines_from_reader<R: tokio::io::AsyncRead + Unpin>(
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

pub(super) async fn get_log_lines(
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
