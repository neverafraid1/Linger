//! Server-owned artifacts keyed by physical version or media path.

use std::path::Path;

use emby_core::config::AppConfig;
use uuid::Uuid;

use crate::probe::delete_central_mediainfo_sidecar;

async fn remove_directory(path: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(path).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), %error, "Cannot remove media artifact directory");
    }
}

/// In-place media changes invalidate derived data but keep managed subtitles.
pub async fn remove_version_caches(cache_dir: &Path, version_id: Uuid) {
    let id = version_id.to_string();
    for subdir in ["bif", "chapters", "subtitles", "attachments"] {
        remove_directory(&cache_dir.join(subdir).join(&id)).await;
    }
}

/// Called only after the version deletion has committed.
pub async fn remove_deleted_media_artifacts(
    config: &AppConfig,
    version_ids: &[Uuid],
    media_paths: &[String],
) {
    for id in version_ids {
        remove_version_caches(&config.cache_dir, *id).await;
        remove_directory(&config.data_dir.join("subtitles").join(id.to_string())).await;
    }
    for path in media_paths {
        delete_central_mediainfo_sidecar(&config.data_dir, Path::new(path)).await;
    }
}
