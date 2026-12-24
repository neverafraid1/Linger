//! Direct item file download and remote STRM download relay.

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use emby_app::direct_link::DirectLinkRequestType;
use emby_core::error::{AppError, AppResult};
use emby_media::strm::{StrmRelayHandler, redact_media_url};

use super::dto::media_protocol_for_path;
use super::query::parse_item_resource_id;
use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::require_item_access;
use crate::routes::direct_link::{DirectLinkRequest, try_direct_link_redirect};
use crate::routes::range::{OUT_OF_RANGE_MESSAGE, RangeRequest, parse_range_request};
use crate::state::ApiState;

// ── 文件下载 ──────────────────────────────────────────────────

pub(super) async fn download_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    method: Method,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
) -> AppResult<Response> {
    serve_item_file(state, auth, method, headers, connect_info, id, true).await
}

pub(super) async fn file_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    method: Method,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
) -> AppResult<Response> {
    // `/Items/{Id}/File` is a content URL, not the policy-gated download
    // feature. Real Emby keeps it accessible when downloads are disabled.
    serve_item_file(state, auth, method, headers, connect_info, id, false).await
}

pub(super) async fn serve_item_file(
    state: ApiState,
    auth: AuthenticatedUser,
    method: Method,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    id: String,
    enforce_download_policy: bool,
) -> AppResult<Response> {
    let uid = parse_item_resource_id(&id)?;
    let row = require_item_access(&state, auth.user_id, uid).await?;
    if enforce_download_policy
        && let Some(user_name) = crate::routes::access::policy_denied_user_name(
            &state,
            auth.user_id,
            "EnableContentDownloading",
        )
        .await?
    {
        return Ok((
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain")],
            format!("User {user_name} does not have access to DownloadContent feature."),
        )
            .into_response());
    }
    if row.is_folder {
        return Err(AppError::NotFound("Item has no downloadable file".into()));
    }
    let path = resolve_download_path(&row)
        .ok_or_else(|| AppError::NotFound("Item has no file path".into()))?;

    if method == Method::GET
        && let Some(response) = try_direct_link_redirect(
            &state,
            &auth,
            &row,
            &path,
            DirectLinkRequest {
                request_type: DirectLinkRequestType::Download,
                headers: &headers,
                connect_info,
                play_session_id: None,
            },
        )
        .await
    {
        return Ok(response);
    }

    if is_remote_download_path(&path) {
        let download_name = safe_remote_download_filename(&row);
        return Ok(relay_remote_download(&state.strm_relay, &path, &download_name, headers).await);
    }

    serve_local_download(&path, headers).await
}

pub(super) async fn serve_local_download(path: &str, headers: HeaderMap) -> AppResult<Response> {
    let metadata = tokio::fs::metadata(path).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot open file: {e}"),
        ))
    })?;
    if !metadata.is_file() {
        return Err(AppError::NotFound("Item has no downloadable file".into()));
    }
    let file_size = metadata.len();

    let content_type = match std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        Some("mov") => "video/quicktime",
        _ => "application/octet-stream",
    };
    let download_name = std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("download");
    let disposition = attachment_header(download_name);
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());

    match range_header.map(|value| parse_range_request(value, file_size)) {
        Some(RangeRequest::OutOfRange) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_TYPE, "text/plain")],
                OUT_OF_RANGE_MESSAGE,
            )
                .into_response());
        }
        Some(RangeRequest::Valid { start, end }) => {
            let file = tokio::fs::File::open(path).await.map_err(|e| {
                AppError::IoError(std::io::Error::new(
                    e.kind(),
                    format!("Cannot open file: {e}"),
                ))
            })?;
            let mut file = file;
            use tokio::io::AsyncSeekExt;
            file.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|e| {
                    AppError::IoError(std::io::Error::new(
                        e.kind(),
                        format!("Cannot seek file: {e}"),
                    ))
                })?;
            let length = end - start + 1;
            let stream = tokio_util::io::ReaderStream::with_capacity(
                tokio::io::AsyncReadExt::take(file, length),
                crate::media_io::MEDIA_STREAM_BUFFER_BYTES,
            );
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_DISPOSITION, disposition)
                .header(header::CONTENT_LENGTH, length.to_string())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{file_size}"),
                )
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::from_stream(stream))
                .map_err(|error| {
                    AppError::InternalError(format!("Cannot build download response: {error}"))
                });
        }
        Some(RangeRequest::Ignore) | None => {}
    }

    let file = tokio::fs::File::open(path).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot open file: {e}"),
        ))
    })?;
    let stream = tokio_util::io::ReaderStream::with_capacity(
        file,
        crate::media_io::MEDIA_STREAM_BUFFER_BYTES,
    );
    let body = axum::body::Body::from_stream(stream);

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, file_size.to_string())
        .body(body)
        .map_err(|error| {
            AppError::InternalError(format!("Cannot build download response: {error}"))
        })
}

pub(super) fn attachment_header(path: &str) -> String {
    format!("attachment; filename=\"{}\"", urlencoding::encode(path))
}

pub(super) fn resolve_download_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_string)
}

pub(super) fn is_remote_download_path(path: &str) -> bool {
    media_protocol_for_path(path).1
}

pub(super) fn safe_remote_download_filename(row: &emby_db::models::MediaItemRow) -> String {
    let base = row
        .path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_stem())
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let trimmed = row.name.trim();
            if trimmed.is_empty() { "media" } else { trimmed }
        });
    let sanitized: String = base
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\r' | '\n' | '"' => '_',
            _ => ch,
        })
        .collect();
    if let Some(container) = row
        .container
        .as_deref()
        .and_then(|c| c.split(',').next())
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric()))
    {
        format!("{sanitized}.{container}")
    } else {
        sanitized
    }
}

pub(super) async fn relay_remote_download(
    relay: &StrmRelayHandler,
    url: &str,
    download_filename: &str,
    headers: HeaderMap,
) -> Response {
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match relay.relay(url, range_header).await {
        Ok(remote) => {
            let status = StatusCode::from_u16(remote.status).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, remote.content_type)
                .header(
                    header::CONTENT_DISPOSITION,
                    attachment_header(download_filename),
                )
                .header(header::ACCEPT_RANGES, "bytes");
            if let Some(size) = remote.content_length {
                builder = builder.header(header::CONTENT_LENGTH, size.to_string());
            }
            if let Some(range) = remote.content_range {
                builder = builder.header(header::CONTENT_RANGE, range);
            }
            builder
                .body(Body::from_stream(remote.stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(err) => {
            tracing::warn!(
                "Remote STRM download failed for {}: {err}",
                redact_media_url(url)
            );
            (StatusCode::BAD_GATEWAY, "Remote STRM source unavailable").into_response()
        }
    }
}
