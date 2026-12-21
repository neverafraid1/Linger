use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use emby_core::{
    error::{AppError, AppResult},
    state::AppState,
};
use emby_media::{process::configure_media_process, strm::redact_media_urls_in_text};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::middleware::public_ids::resolve_media_resource_id_cached;
use crate::routes::access::can_access_library;
use crate::state::ApiState;

const DEFAULT_WIDTH: i32 = 320;
const MIN_WIDTH: i32 = 120;
const MAX_WIDTH: i32 = 640;
const DEFAULT_INTERVAL_SECS: u32 = 10;
const MAX_THUMBNAILS: u32 = 720;
const BIF_TAG_METADATA_CONCURRENCY: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BifFrame {
    pub position_ticks: i64,
    pub image_tag: String,
    pub file_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BifManifest {
    pub width: i32,
    pub interval_ms: u32,
    pub aspect_ratio: Option<f64>,
    pub thumbnails: Vec<BifFrame>,
}

#[derive(Debug, Clone)]
pub struct BifAsset {
    pub manifest: BifManifest,
    pub bif_path: PathBuf,
}

/// BIF assets are produced by background media work. Reads must never start a
/// full FFmpeg extraction: Emby's BifService serves an empty set until an
/// asset already exists.
pub async fn cached_bif_asset(
    state: &AppState,
    row: &emby_db::models::MediaItemRow,
    requested_width: Option<i32>,
) -> Option<BifAsset> {
    let width = normalize_width(requested_width);
    let dir = state
        .config
        .cache_dir
        .join("bif")
        .join(row.id.to_string())
        .join(width.to_string());
    let manifest_path = dir.join("manifest.json");
    let bif_path = dir.join("index.bif");
    read_cached_manifest(&manifest_path, &bif_path)
        .await
        .map(|manifest| BifAsset { manifest, bif_path })
}

/// The reference server represents a missing thumbnail set as an otherwise
/// valid empty BIF file. Its fixed ten-second interval is part of the binary
/// header even though no frames are present.
pub fn empty_bif_bytes() -> Vec<u8> {
    let mut data = Vec::with_capacity(72);
    data.extend_from_slice(&[0x89, b'B', b'I', b'F', b'\r', b'\n', 0x1a, b'\n']);
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&(DEFAULT_INTERVAL_SECS * 1000).to_le_bytes());
    data.extend_from_slice(&[0u8; 44]);
    data.extend_from_slice(&u32::MAX.to_le_bytes());
    data.extend_from_slice(&72u32.to_le_bytes());
    data
}

/// Resolves an item for BIF reads. Emby accepts well-formed but unknown item
/// IDs and returns an empty BIF/thumbnail set; only a non-numeric, non-GUID
/// identifier is a GUID parsing error.
pub async fn accessible_bif_item(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    if Uuid::parse_str(id).is_err() && id.parse::<i64>().is_err() {
        return Err(AppError::PlainText {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? else {
        return Ok(None);
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Ok(None);
    };
    if !can_access_library(state, user_id, item.library_id).await? {
        return Err(AppError::NotFound(format!("Item {item_id} not found")));
    }
    Ok(Some(item))
}

pub async fn ensure_bif_asset(
    state: &AppState,
    row: &emby_db::models::MediaItemRow,
    requested_width: Option<i32>,
) -> AppResult<BifAsset> {
    let width = normalize_width(requested_width);
    let dir = state
        .config
        .cache_dir
        .join("bif")
        .join(row.id.to_string())
        .join(width.to_string());
    let manifest_path = dir.join("manifest.json");
    let bif_path = dir.join("index.bif");

    if let Some(manifest) = read_cached_manifest(&manifest_path, &bif_path).await {
        return Ok(BifAsset { manifest, bif_path });
    }

    generate_bif_asset(state, row, width, &dir, &manifest_path, &bif_path).await
}

fn normalize_width(width: Option<i32>) -> i32 {
    width
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

async fn read_cached_manifest(manifest_path: &Path, bif_path: &Path) -> Option<BifManifest> {
    match tokio::fs::metadata(bif_path).await {
        Ok(meta) if meta.len() == 0 => return None,
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                path = %bif_path.display(),
                %error,
                "Failed to inspect cached BIF file; regenerating"
            );
            return None;
        }
    }
    let bytes = match tokio::fs::read(manifest_path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(
                path = %manifest_path.display(),
                %error,
                "Failed to read cached BIF manifest; regenerating"
            );
            return None;
        }
    };
    let manifest: BifManifest = match serde_json::from_slice(&bytes) {
        Ok(manifest) => manifest,
        Err(error) => {
            tracing::warn!(
                path = %manifest_path.display(),
                %error,
                "Failed to parse cached BIF manifest; regenerating"
            );
            return None;
        }
    };
    (!manifest.thumbnails.is_empty()).then_some(manifest)
}

async fn generate_bif_asset(
    state: &AppState,
    row: &emby_db::models::MediaItemRow,
    width: i32,
    dir: &Path,
    manifest_path: &Path,
    bif_path: &Path,
) -> AppResult<BifAsset> {
    let input = resolve_play_path(row)
        .ok_or_else(|| AppError::NotFound(format!("Item {} has no file path", row.id)))?;

    tokio::fs::create_dir_all(dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create BIF cache directory: {e}"),
        ))
    })?;
    clear_generated_frames(dir).await?;

    let ffprobe_path = state.ffprobe_path().await;
    let ffmpeg_path = state.ffmpeg_path().await;
    let environment = state.ffmpeg_environment().await;
    let duration_secs = match row.run_time_ticks {
        Some(ticks) if ticks > 0 => ticks as f64 / 10_000_000.0,
        _ => probe_duration_secs(&ffprobe_path, &input, &environment).await?,
    };
    if duration_secs <= 0.0 {
        return Err(AppError::NotFound("Cannot determine video duration".into()));
    }

    let interval_secs = choose_interval_secs(duration_secs);
    run_ffmpeg_thumbnail_extract(
        &ffmpeg_path,
        &input,
        dir,
        width,
        interval_secs,
        &environment,
    )
    .await?;

    let frames = collect_frames(dir, interval_secs).await?;
    if frames.is_empty() {
        return Err(AppError::NotFound(
            "No seek thumbnails were generated".into(),
        ));
    }

    let aspect_ratio = row
        .width
        .zip(row.height)
        .and_then(|(w, h)| (h > 0).then_some(w as f64 / h as f64));
    let manifest = BifManifest {
        width,
        interval_ms: interval_secs * 1000,
        aspect_ratio,
        thumbnails: frames,
    };
    write_bif_file(bif_path, &manifest, dir).await?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| AppError::InternalError(format!("Cannot encode BIF manifest: {e}")))?;
    tokio::fs::write(manifest_path, manifest_bytes)
        .await
        .map_err(AppError::IoError)?;

    Ok(BifAsset {
        manifest,
        bif_path: bif_path.to_path_buf(),
    })
}

fn resolve_play_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    let raw = row.path.as_deref()?;
    if raw.to_lowercase().ends_with(".strm") {
        if let Some(target) = row.extra_data.get("StrmTarget").and_then(|v| v.as_str()) {
            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }
    Some(raw.to_string())
}

fn choose_interval_secs(duration_secs: f64) -> u32 {
    let capped = (duration_secs / MAX_THUMBNAILS as f64).ceil() as u32;
    DEFAULT_INTERVAL_SECS.max(capped)
}

async fn clear_generated_frames(dir: &Path) -> AppResult<()> {
    let mut entries = tokio::fs::read_dir(dir).await.map_err(AppError::IoError)?;
    while let Some(entry) = entries.next_entry().await.map_err(AppError::IoError)? {
        let path = entry.path();
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        if name.starts_with("frame_") && name.ends_with(".jpg") || name == "index.bif" {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(AppError::IoError(std::io::Error::new(
                        error.kind(),
                        format!("Cannot remove stale BIF file {}: {error}", path.display()),
                    )));
                }
            }
        }
    }
    Ok(())
}

async fn probe_duration_secs(
    ffprobe_path: &Path,
    input: &str,
    environment: &[(String, String)],
) -> AppResult<f64> {
    let mut command = tokio::process::Command::new(ffprobe_path);
    configure_media_process(
        command
            .args([
                "-v",
                "quiet",
                "-nostdin",
                "-print_format",
                "json",
                "-show_format",
                input,
            ])
            .kill_on_drop(true),
        environment,
    );
    let output = command
        .output()
        .await
        .map_err(|e| AppError::InternalError(format!("ffprobe failed: {e}")))?;
    if !output.status.success() {
        return Err(AppError::InternalError(
            "ffprobe could not read duration".into(),
        ));
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        AppError::InternalError(format!("ffprobe returned invalid duration JSON: {error}"))
    })?;
    Ok(json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0))
}

async fn run_ffmpeg_thumbnail_extract(
    ffmpeg_path: &Path,
    input: &str,
    dir: &Path,
    width: i32,
    interval_secs: u32,
    environment: &[(String, String)],
) -> AppResult<()> {
    let output_pattern = dir.join("frame_%05d.jpg");
    let filter = format!("fps=1/{interval_secs},scale={width}:-2");
    let mut command = tokio::process::Command::new(ffmpeg_path);
    configure_media_process(
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                // BIF generation is a background cache warmer. Keep decoder
                // frame queues bounded so a 4K source cannot crowd out
                // interactive playback.
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-y",
                "-i",
                input,
                "-vf",
                &filter,
                "-q:v",
                "5",
            ])
            .arg(&output_pattern)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true),
        environment,
    );
    let output = command
        .output()
        .await
        .map_err(|e| AppError::InternalError(format!("ffmpeg thumbnail extraction failed: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = redact_media_urls_in_text(stderr.trim())
            .chars()
            .take(1_000)
            .collect::<String>();
        let detail = (!detail.is_empty()).then(|| format!(": {detail}"));
        return Err(AppError::InternalError(format!(
            "ffmpeg thumbnail extraction exited with {}{}",
            output.status,
            detail.unwrap_or_default(),
        )));
    }
    Ok(())
}

async fn collect_frames(dir: &Path, interval_secs: u32) -> AppResult<Vec<BifFrame>> {
    let mut paths = Vec::new();
    let mut entries = tokio::fs::read_dir(dir).await.map_err(AppError::IoError)?;
    while let Some(entry) = entries.next_entry().await.map_err(AppError::IoError)? {
        let path = entry.path();
        if path.extension().and_then(|v| v.to_str()) == Some("jpg") {
            paths.push(path);
        }
    }
    paths.sort();

    Ok(stream::iter(paths)
        .map(|path| async move {
            let file_name = path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("frame.jpg")
                .to_string();
            let image_tag = hash_file_tag(&path).await;
            (file_name, image_tag)
        })
        // `buffered` retains the sorted directory order while allowing the
        // metadata lookups to use Tokio's blocking pool instead of holding an
        // async worker on up to 720 synchronous `stat` calls.
        .buffered(BIF_TAG_METADATA_CONCURRENCY)
        .enumerate()
        .map(|(index, (file_name, image_tag))| BifFrame {
            position_ticks: index as i64 * interval_secs as i64 * 10_000_000,
            image_tag,
            file_name,
        })
        .collect()
        .await)
}

async fn write_bif_file(bif_path: &Path, manifest: &BifManifest, dir: &Path) -> AppResult<()> {
    let parent = bif_path
        .parent()
        .ok_or_else(|| AppError::InternalError("BIF output has no parent directory".into()))?;
    let temporary = parent.join(format!(".index-{}.bif.tmp", Uuid::new_v4().simple()));
    if let Err(error) = write_bif_file_inner(&temporary, manifest, dir).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error);
    }
    if let Err(error) = tokio::fs::rename(&temporary, bif_path).await {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(AppError::IoError(std::io::Error::new(
            error.kind(),
            format!("Cannot publish BIF file: {error}"),
        )));
    }
    Ok(())
}

async fn write_bif_file_inner(path: &Path, manifest: &BifManifest, dir: &Path) -> AppResult<()> {
    let count = u32::try_from(manifest.thumbnails.len())
        .map_err(|_| AppError::InternalError("Too many BIF thumbnails".into()))?;
    let mut offset = 64_u64
        .checked_add(u64::from(count + 1) * 8)
        .ok_or_else(|| AppError::InternalError("BIF index is too large".into()))?;
    let mut offsets = Vec::with_capacity(manifest.thumbnails.len());
    for frame in &manifest.thumbnails {
        offsets.push(u32::try_from(offset).map_err(|_| {
            AppError::InternalError("BIF output exceeds the 4 GiB format limit".into())
        })?);
        let size = tokio::fs::metadata(dir.join(&frame.file_name))
            .await
            .map_err(AppError::IoError)?
            .len();
        offset = offset
            .checked_add(size)
            .ok_or_else(|| AppError::InternalError("BIF output size overflow".into()))?;
    }
    let final_offset = u32::try_from(offset)
        .map_err(|_| AppError::InternalError("BIF output exceeds the 4 GiB format limit".into()))?;

    let mut output = tokio::fs::File::create(path)
        .await
        .map_err(AppError::IoError)?;
    output
        .write_all(&[0x89, b'B', b'I', b'F', b'\r', b'\n', 0x1a, b'\n'])
        .await?;
    output.write_all(&0u32.to_le_bytes()).await?;
    output.write_all(&count.to_le_bytes()).await?;
    output
        .write_all(&manifest.interval_ms.to_le_bytes())
        .await?;
    output.write_all(&[0u8; 44]).await?;
    for (index, offset) in offsets.into_iter().enumerate() {
        output.write_all(&(index as u32).to_le_bytes()).await?;
        output.write_all(&offset.to_le_bytes()).await?;
    }
    output.write_all(&u32::MAX.to_le_bytes()).await?;
    output.write_all(&final_offset.to_le_bytes()).await?;

    for frame in &manifest.thumbnails {
        let mut image = tokio::fs::File::open(dir.join(&frame.file_name))
            .await
            .map_err(AppError::IoError)?;
        tokio::io::copy(&mut image, &mut output)
            .await
            .map_err(AppError::IoError)?;
    }
    output.flush().await.map_err(AppError::IoError)
}

async fn hash_file_tag(path: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;

    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    if let Ok(meta) = tokio::fs::metadata(path).await {
        meta.len().hash(&mut h);
        if let Ok(modified) = meta.modified() {
            modified.hash(&mut h);
        }
    }
    format!("{:016x}", h.finish())
}

#[cfg(test)]
mod tests {
    use super::empty_bif_bytes;

    #[test]
    fn empty_bif_binary_matches_reference_emby_header() {
        let bytes = empty_bif_bytes();
        assert_eq!(bytes.len(), 72);
        assert_eq!(
            &bytes[..8],
            &[0x89, b'B', b'I', b'F', b'\r', b'\n', 0x1a, b'\n']
        );
        assert_eq!(&bytes[8..12], &0u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &0u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &10_000u32.to_le_bytes());
        assert_eq!(&bytes[64..68], &u32::MAX.to_le_bytes());
        assert_eq!(&bytes[68..72], &72u32.to_le_bytes());
    }
}
