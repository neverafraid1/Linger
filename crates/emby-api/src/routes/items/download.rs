//! Direct item file download and remote STRM download relay.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Extension, Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use emby_app::direct_link::DirectLinkRequestType;
use emby_core::error::{AppError, AppResult};

use super::dto::media_protocol_for_path;
use super::query::parse_item_resource_id;
use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::require_item_with_permissions;
use crate::routes::direct_link::{DirectLinkRequest, try_direct_link_redirect};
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
    let (row, permissions) = require_item_with_permissions(&state, auth.user_id, uid).await?;
    if (enforce_download_policy || !permissions.allows("EnableMediaPlayback"))
        && let Some(user_name) = permissions
            .denied_user_name(&state, auth.user_id, "EnableContentDownloading")
            .await?
    {
        let feature = if enforce_download_policy {
            "DownloadContent"
        } else {
            "MediaPlayback"
        };
        return Ok((
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain")],
            format!("User {user_name} does not have access to {feature} feature."),
        )
            .into_response());
    }
    if row.is_folder {
        return Err(AppError::NotFound("Item has no downloadable file".into()));
    }
    let path = row
        .play_path()
        .ok_or_else(|| AppError::NotFound("Item has no file path".into()))?;

    if method == Method::GET
        && let Some(response) = try_direct_link_redirect(
            &state,
            &auth,
            &row,
            path,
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

    if media_protocol_for_path(path).1 {
        let download_name = safe_remote_download_filename(&row);
        return Ok(crate::media_io::relay_remote_media(
            &state.strm_relay,
            path,
            "application/octet-stream",
            headers,
            Some(attachment_header(&download_name)),
        )
        .await);
    }

    serve_local_download(path, headers).await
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
    crate::media_io::serve_local_media(path, file_size, content_type, headers, Some(disposition))
        .await
        .map_err(|(op, error)| {
            AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot {op} file: {error}"),
            ))
        })
}

pub(super) fn attachment_header(path: &str) -> String {
    format!("attachment; filename=\"{}\"", urlencoding::encode(path))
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
