//! Unified filesystem I/O classification and Fail-Closed HTTP error mapping.
//!
//! On NAS / FUSE / network mounts (such as CloudDrive2), transient I/O errors
//! (`EIO`, `ENOTCONN`, `ESTALE`, `EACCES`, `EMFILE`) are operational realities
//! rather than proof that a file was deleted.
//!
//! Callers MUST strictly separate:
//! - [`LocalFileProbe::Missing`] (`ErrorKind::NotFound` or non-regular file):
//!   safe to return `404` or prune stale DB references.
//! - [`LocalFileProbe::Unavailable`] (all other I/O errors): Fail-Closed—log a
//!   warning, NEVER delete database references, and return `503 Service
//!   Unavailable`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

/// Read buffer capacity for high-throughput media streaming, downloads, HLS
/// segments, and backup transfers. Using 256 KiB instead of `ReaderStream`'s
/// 4 KiB default cuts Tokio blocking-pool dispatches and `read()` syscalls by
/// 64× under 100+ concurrent video streams.
pub(crate) const MEDIA_STREAM_BUFFER_BYTES: usize = 256 * 1024;

/// Removes an unpublished temporary file on error, timeout or cancellation.
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }

    pub(crate) async fn remove_now(mut self) {
        if let Some(path) = self.path.take() {
            Self::log_removal_error(&path, tokio::fs::remove_file(&path).await);
        }
    }

    fn log_removal_error(path: &Path, result: std::io::Result<()>) {
        if let Err(error) = result
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "Cannot remove temporary file");
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                // runtime-guard: allow-blocking(spawn_blocking)
                Self::log_removal_error(&path, std::fs::remove_file(&path));
            });
        } else {
            // runtime-guard: allow-blocking(drop-fallback-without-tokio-runtime)
            Self::log_removal_error(&path, std::fs::remove_file(&path));
        }
    }
}

/// Result of inspecting a local file path before serving or pruning DB state.
#[derive(Debug)]
pub(crate) enum LocalFileProbe {
    /// Regular file exists and is accessible.
    File(std::fs::Metadata),
    /// Definitively absent (`NotFound`) or replaced by a non-file entry.
    /// ONLY this variant may trigger `404` or database reference cleanup.
    Missing,
    /// Storage, mount, permission, or descriptor error. Must Fail-Closed.
    Unavailable(std::io::Error),
}

/// Inspect a local file path without collapsing transient I/O faults into
/// "missing".
pub(crate) async fn probe_local_file(path: &Path) -> LocalFileProbe {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => LocalFileProbe::File(metadata),
        Ok(_) => LocalFileProbe::Missing,
        Err(error) if error.kind() == ErrorKind::NotFound => LocalFileProbe::Missing,
        Err(error) => LocalFileProbe::Unavailable(error),
    }
}

/// Map a filesystem `std::io::Error` to an HTTP response, returning the
/// caller's `404` response ONLY on `ErrorKind::NotFound`.
pub(crate) fn file_io_error_response(
    path: &str,
    resource: &'static str,
    op: &'static str,
    not_found_response: impl FnOnce() -> Response,
    error: std::io::Error,
) -> Response {
    match error.kind() {
        ErrorKind::NotFound => not_found_response(),
        ErrorKind::InvalidData => {
            tracing::warn!(path, resource, op, %error, "Corrupt or invalid media/cache file");
            (StatusCode::INTERNAL_SERVER_ERROR, "Invalid media file").into_response()
        }
        kind => {
            tracing::warn!(
                path,
                resource,
                op,
                ?kind,
                %error,
                "Storage I/O error while accessing file"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Media file temporarily unavailable",
            )
                .into_response()
        }
    }
}

/// Standardized `503 Service Unavailable` response for transient image storage
/// I/O errors.
pub(crate) fn image_unavailable_response(
    path: &str,
    op: &'static str,
    error: &std::io::Error,
) -> Response {
    tracing::warn!(
        path,
        op,
        kind = ?error.kind(),
        %error,
        "Storage I/O error while serving image"
    );
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Image temporarily unavailable",
    )
        .into_response()
}

/// Map an `image::ImageError` during on-demand rendering without disguising
/// transient storage errors or worker failures as `404 Not Found`.
pub(crate) fn image_render_error_response(path: &str, error: image::ImageError) -> Response {
    match error {
        image::ImageError::IoError(io_error) if io_error.kind() == ErrorKind::NotFound => {
            (StatusCode::NOT_FOUND, "Image not found").into_response()
        }
        image::ImageError::IoError(io_error)
            if matches!(io_error.kind(), ErrorKind::InvalidData | ErrorKind::Other) =>
        {
            tracing::warn!(path, kind = ?io_error.kind(), error = %io_error, "Cannot render stored image");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image").into_response()
        }
        image::ImageError::IoError(io_error) => {
            image_unavailable_response(path, "render_read", &io_error)
        }
        other => {
            tracing::warn!(path, error = %other, "Cannot decode or render stored image");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to render image").into_response()
        }
    }
}

/// Canonical media container -> MIME mapping shared across streaming,
/// `MediaSourceInfo`, and `BaseItemDto`.
pub(crate) fn known_container_mime(container: &str) -> Option<&'static str> {
    for candidate in container.split(',') {
        let mime = match candidate
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "mp4" | "m4v" => Some("video/mp4"),
            "mkv" | "matroska" => Some("video/x-matroska"),
            "ts" | "m2ts" | "mts" | "mpegts" => Some("video/mp2t"),
            "webm" => Some("video/webm"),
            "mov" | "qt" => Some("video/quicktime"),
            "avi" => Some("video/x-msvideo"),
            "wmv" | "asf" => Some("video/x-ms-wmv"),
            "flv" => Some("video/x-flv"),
            "mpg" | "mpeg" => Some("video/mpeg"),
            "m4s" => Some("video/iso.segment"),
            "vtt" | "webvtt" => Some("text/vtt"),
            "mp3" => Some("audio/mpeg"),
            "aac" => Some("audio/aac"),
            "m4a" => Some("audio/mp4"),
            "ogg" | "oga" => Some("audio/ogg"),
            "flac" => Some("audio/flac"),
            "wav" => Some("audio/wav"),
            "m3u8" => Some("application/x-mpegURL"),
            _ => None,
        };
        if mime.is_some() {
            return mime;
        }
    }
    None
}

/// Container -> HTTP `Content-Type`, falling back to `application/octet-stream`.
pub(crate) fn container_to_mime(container: &str) -> &'static str {
    known_container_mime(container).unwrap_or("application/octet-stream")
}

/// Infer a concrete MIME type for a media source from its container or path
/// extension (ignoring `.strm` wrappers and unknown extensions).
pub(crate) fn media_mime_type(container: Option<&str>, path: Option<&str>) -> Option<&'static str> {
    if let Some(container) = container
        && !container.eq_ignore_ascii_case("strm")
        && let Some(mime) = known_container_mime(container)
    {
        return Some(mime);
    }
    let ext = path
        .and_then(|value| value.split('?').next())
        .and_then(|value| Path::new(value).extension())
        .and_then(|value| value.to_str())?;
    if ext.eq_ignore_ascii_case("strm") {
        return None;
    }
    known_container_mime(ext)
}

pub(crate) async fn media_source_for_probe(
    row: &emby_db::models::MediaItemRow,
) -> emby_core::error::AppResult<Option<emby_media::strm::MediaSource>> {
    if let Some(target) = row.strm_target() {
        return Ok(Some(media_source_from_path_or_url(target)));
    }

    let Some(path) = row
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    if path.to_ascii_lowercase().ends_with(".strm") {
        let content = emby_media::strm::read_strm_file(Path::new(path))
            .await
            .map_err(|error| {
                emby_core::error::AppError::InternalError(format!(
                    "Failed to read STRM file '{path}': {error}"
                ))
            })?;
        return Ok(Some(emby_media::strm::MediaSource::from_strm_content(
            &content,
        )?));
    }
    Ok(Some(media_source_from_path_or_url(path)))
}

pub(crate) fn media_source_from_path_or_url(path: &str) -> emby_media::strm::MediaSource {
    if is_remote_media_target(path) {
        emby_media::strm::MediaSource::Remote {
            url: path.to_string(),
        }
    } else {
        emby_media::strm::MediaSource::local(PathBuf::from(path))
    }
}

pub(crate) fn is_remote_media_target(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.starts_with("http://")
        || path.starts_with("https://")
        || path.starts_with("rtmp://")
        || path.starts_with("rtsp://")
}

#[cfg(test)]
mod tests {
    use super::{
        LocalFileProbe, TempFileGuard, file_io_error_response, image_render_error_response,
        probe_local_file,
    };
    use axum::{http::StatusCode, response::IntoResponse};
    use std::io::ErrorKind;
    use std::time::Duration;

    #[tokio::test]
    async fn temp_file_guard_remove_now_deletes_file_asynchronously() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.tmp");
        tokio::fs::write(&path, b"data").await.unwrap();
        let guard = TempFileGuard::new(path.clone());

        guard.remove_now().await;

        assert!(!tokio::fs::try_exists(&path).await.unwrap());
    }

    #[tokio::test]
    async fn temp_file_guard_drop_inside_tokio_removes_file_off_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.tmp");
        tokio::fs::write(&path, b"data").await.unwrap();
        let guard = TempFileGuard::new(path.clone());

        drop(guard);

        tokio::time::timeout(Duration::from_secs(2), async {
            while tokio::fs::try_exists(&path).await.unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("temporary file still exists two seconds after dropping the guard");
    }

    #[tokio::test]
    async fn probe_local_file_distinguishes_file_missing_and_directory() {
        let dir = std::env::temp_dir().join(format!("linlang-media-io-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("poster.jpg");
        std::fs::write(&file, b"img").unwrap();
        let missing = dir.join("missing.jpg");

        assert!(matches!(
            probe_local_file(&file).await,
            LocalFileProbe::File(_)
        ));
        assert!(matches!(
            probe_local_file(&missing).await,
            LocalFileProbe::Missing
        ));
        assert!(matches!(
            probe_local_file(&dir).await,
            LocalFileProbe::Missing
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_io_error_maps_only_not_found_to_404() {
        let not_found = file_io_error_response(
            "/media/a.mkv",
            "media",
            "open",
            || (StatusCode::NOT_FOUND, "missing").into_response(),
            std::io::Error::new(ErrorKind::NotFound, "no such file"),
        );
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

        let eio = file_io_error_response(
            "/media/a.mkv",
            "media",
            "open",
            || (StatusCode::NOT_FOUND, "missing").into_response(),
            std::io::Error::new(ErrorKind::PermissionDenied, "eacces"),
        );
        assert_eq!(eio.status(), StatusCode::SERVICE_UNAVAILABLE);

        let corrupt = file_io_error_response(
            "/media/a.srt",
            "subtitle",
            "read",
            || (StatusCode::NOT_FOUND, "missing").into_response(),
            std::io::Error::new(ErrorKind::InvalidData, "bad utf8"),
        );
        assert_eq!(corrupt.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn image_render_error_maps_only_not_found_io_error_to_404() {
        let not_found = image_render_error_response(
            "/cache/a.jpg",
            image::ImageError::IoError(std::io::Error::new(ErrorKind::NotFound, "gone")),
        );
        assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

        let denied = image_render_error_response(
            "/cache/a.jpg",
            image::ImageError::IoError(std::io::Error::new(ErrorKind::PermissionDenied, "eacces")),
        );
        assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);

        let too_large = image_render_error_response(
            "/cache/a.jpg",
            image::ImageError::IoError(std::io::Error::new(ErrorKind::InvalidData, "too large")),
        );
        assert_eq!(too_large.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn container_and_media_mime_mapping_is_consistent() {
        use super::{container_to_mime, media_mime_type};
        assert_eq!(container_to_mime("mkv"), "video/x-matroska");
        assert_eq!(container_to_mime("matroska,webm"), "video/x-matroska");
        assert_eq!(container_to_mime("mp4"), "video/mp4");
        assert_eq!(container_to_mime("unknown"), "application/octet-stream");
        assert_eq!(
            media_mime_type(Some("strm"), Some("/media/movie.strm")),
            None
        );
        assert_eq!(
            media_mime_type(None, Some("/media/episode.mkv")),
            Some("video/x-matroska")
        );
        assert_eq!(
            media_mime_type(Some("matroska,webm"), None),
            Some("video/x-matroska")
        );
    }
}
