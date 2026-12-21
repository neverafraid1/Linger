//! Mount anomaly protection and scan-time safety guards.

use std::path::{Path, PathBuf};

pub(crate) fn library_option_bool(options: &serde_json::Value, key: &str, default: bool) -> bool {
    options
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

pub(crate) fn should_extract_media_info_during_scan(
    skip_enrichment: bool,
    global_scan_extract_media_info: bool,
    options: &serde_json::Value,
) -> bool {
    !skip_enrichment
        && global_scan_extract_media_info
        && library_option_bool(options, "LingerExtractMediaInfoDuringLibraryScan", true)
}

pub(crate) fn library_mount_sentinel_file(options: &serde_json::Value) -> Option<String> {
    options
        .get("LingerMountSentinelFile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn configured_library_root_paths(paths: &serde_json::Value) -> Vec<PathBuf> {
    let mut configured: Vec<PathBuf> = paths
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    configured.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    let mut library_paths = Vec::with_capacity(configured.len());
    for path in configured {
        if !library_paths
            .iter()
            .any(|parent: &PathBuf| path.starts_with(parent))
        {
            library_paths.push(path);
        }
    }
    library_paths
}

pub(crate) fn validate_sentinel_file_name(name: &str) -> Result<&Path, String> {
    let path = Path::new(name);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(path),
        _ => Err(format!(
            "Invalid LingerMountSentinelFile '{name}': must be a single file name without path separators"
        )),
    }
}

pub(crate) async fn check_library_mount_health(
    library_paths: &[PathBuf],
    sentinel_file: Option<&str>,
) -> Result<(), String> {
    let sentinel_name = sentinel_file.map(validate_sentinel_file_name).transpose()?;
    for root in library_paths {
        let metadata = tokio::fs::metadata(root).await.map_err(|error| {
            format!("Library root '{}' is inaccessible: {error}", root.display())
        })?;
        if !metadata.is_dir() {
            return Err(format!(
                "Library root '{}' is not a directory",
                root.display()
            ));
        }
        if let Some(sentinel) = sentinel_name {
            let sentinel_path = root.join(sentinel);
            tokio::fs::metadata(&sentinel_path).await.map_err(|error| {
                format!(
                    "Mount sentinel '{}' missing under library root '{}': {error}",
                    sentinel.display(),
                    root.display()
                )
            })?;
        }
    }
    Ok(())
}

pub(crate) async fn root_directory_is_empty(root: &Path) -> std::io::Result<bool> {
    let mut entries = tokio::fs::read_dir(root).await?;
    Ok(entries.next_entry().await?.is_none())
}

pub(crate) async fn count_library_physical_versions(
    pool: &emby_db::PgPool,
    library_id: uuid::Uuid,
) -> anyhow::Result<usize> {
    Ok(emby_db::repo::items::count_library_physical_versions(pool, library_id).await?)
}

/// Evaluates whether a full-library deletion pass should be blocked to guard
/// against detached FUSE/CD2/network mounts that appear as empty or truncated
/// directories without returning filesystem I/O errors.
pub(crate) fn evaluate_reconcile_delete_protection(
    existing_db_count: usize,
    discovered_count: usize,
    missing_count: usize,
    min_items: usize,
    max_ratio_percent: u8,
    allow_mass_delete: bool,
) -> Result<(), String> {
    if allow_mass_delete || missing_count == 0 || existing_db_count < min_items {
        return Ok(());
    }
    if discovered_count == 0 {
        return Err(format!(
            "scan discovered 0 files for a library with {existing_db_count} existing items (threshold >= {min_items}); likely detached mount"
        ));
    }
    let max_ratio = usize::from(max_ratio_percent.min(100));
    if max_ratio < 100
        && missing_count.saturating_mul(100) > existing_db_count.saturating_mul(max_ratio)
    {
        return Err(format!(
            "reconcile would delete {missing_count}/{existing_db_count} items (exceeds {max_ratio}% safety ceiling; set LingerAllowMassDelete=true or adjust SCAN_DELETE_PROTECT_MAX_RATIO_PERCENT to override)"
        ));
    }
    Ok(())
}
