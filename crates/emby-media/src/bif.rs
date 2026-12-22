//! Seek-preview BIF archive generation and disk cache reading.
//!
//! Lives in `emby-media` so both API routes and background video preview
//! workers share the exact same implementation without cross-layer coupling.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use emby_core::error::{AppError, AppResult};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::{process::force_direct_media_network, strm::redact_media_urls_in_text};

const DEFAULT_WIDTH: i32 = 320;
const MIN_WIDTH: i32 = 120;
const MAX_WIDTH: i32 = 640;
const DEFAULT_INTERVAL_SECS: u32 = 10;
const MAX_THUMBNAILS: u32 = 720;
const BIF_TAG_METADATA_CONCURRENCY: usize = 16;
const FFPROBE_DURATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const FFMPEG_BIF_EXTRACT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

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

/// Parameters required to generate a cached BIF preview archive for one media item.
pub struct BifGenerateParams<'a> {
    pub cache_dir: &'a Path,
    pub ffmpeg_path: &'a Path,
    pub ffprobe_path: &'a Path,
    pub item_id: Uuid,
    pub media_input: &'a str,
    pub run_time_ticks: Option<i64>,
    pub width_px: Option<i32>,
    pub height_px: Option<i32>,
    pub requested_width: Option<i32>,
    pub cancel_rx: Option<&'a tokio::sync::watch::Receiver<bool>>,
}

/// Read an already-generated BIF asset from the disk cache without invoking FFmpeg.
pub async fn cached_bif_asset_for_item(
    cache_dir: &Path,
    item_id: Uuid,
    requested_width: Option<i32>,
) -> Option<BifAsset> {
    let width = normalize_width(requested_width);
    let dir = cache_dir
        .join("bif")
        .join(item_id.to_string())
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

/// Ensure a BIF preview archive exists on disk for the target media item,
/// returning the cached asset immediately if present.
pub async fn ensure_bif_asset_for_item(params: BifGenerateParams<'_>) -> AppResult<BifAsset> {
    let width = normalize_width(params.requested_width);
    let dir = params
        .cache_dir
        .join("bif")
        .join(params.item_id.to_string())
        .join(width.to_string());
    let manifest_path = dir.join("manifest.json");
    let bif_path = dir.join("index.bif");

    if let Some(manifest) = read_cached_manifest(&manifest_path, &bif_path).await {
        return Ok(BifAsset { manifest, bif_path });
    }

    generate_bif_asset(params, width, &dir, &manifest_path, &bif_path).await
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
    params: BifGenerateParams<'_>,
    width: i32,
    dir: &Path,
    manifest_path: &Path,
    bif_path: &Path,
) -> AppResult<BifAsset> {
    if params.cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    tokio::fs::create_dir_all(dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create BIF cache directory: {e}"),
        ))
    })?;
    clear_generated_frames(dir).await?;

    let duration_secs = match params.run_time_ticks {
        Some(ticks) if ticks > 0 => ticks as f64 / 10_000_000.0,
        _ => probe_duration_secs(params.ffprobe_path, params.media_input, params.cancel_rx).await?,
    };
    if duration_secs <= 0.0 {
        return Err(AppError::NotFound("Cannot determine video duration".into()));
    }

    let interval_secs = choose_interval_secs(duration_secs);
    let staging_dir = dir.join(format!(".frames-{}", Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .map_err(AppError::IoError)?;

    let build_result = async {
        run_ffmpeg_thumbnail_extract(
            params.ffmpeg_path,
            params.media_input,
            &staging_dir,
            width,
            interval_secs,
            params.cancel_rx,
        )
        .await?;

        let frames = collect_frames(&staging_dir, interval_secs).await?;
        if frames.is_empty() {
            return Err(AppError::NotFound(
                "No seek thumbnails were generated".into(),
            ));
        }

        let aspect_ratio = params
            .width_px
            .zip(params.height_px)
            .and_then(|(w, h)| (h > 0).then_some(w as f64 / h as f64));
        let manifest = BifManifest {
            width,
            interval_ms: interval_secs * 1000,
            aspect_ratio,
            thumbnails: frames,
        };
        write_bif_file(bif_path, &manifest, &staging_dir).await?;
        write_manifest_file(manifest_path, &manifest).await?;

        Ok(BifAsset {
            manifest,
            bif_path: bif_path.to_path_buf(),
        })
    }
    .await;

    // Always clean up raw extracted JPEG frames now that they are packed into
    // `index.bif` (or if extraction failed/cancelled), preventing 2x disk bloat.
    if let Err(error) = tokio::fs::remove_dir_all(&staging_dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %staging_dir.display(),
            %error,
            "Failed to remove BIF staging frame directory"
        );
    }

    build_result
}

async fn write_manifest_file(manifest_path: &Path, manifest: &BifManifest) -> AppResult<()> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| AppError::InternalError(format!("Cannot encode BIF manifest: {e}")))?;
    let parent = manifest_path
        .parent()
        .ok_or_else(|| AppError::InternalError("BIF manifest has no parent directory".into()))?;
    let temporary = parent.join(format!(".manifest-{}.json.tmp", Uuid::new_v4().simple()));
    let write_res = async {
        let mut file = tokio::fs::File::create(&temporary).await?;
        file.write_all(&manifest_bytes).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary, manifest_path).await
    }
    .await;
    if let Err(error) = write_res {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(AppError::IoError(error));
    }
    Ok(())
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
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<f64> {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    let mut command = tokio::process::Command::new(ffprobe_path);
    force_direct_media_network(
        command
            .args([
                "-v",
                "quiet",
                "-print_format",
                "json",
                "-show_format",
                input,
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true),
    );
    let output = wait_command_output_cancelable(
        command,
        FFPROBE_DURATION_TIMEOUT,
        cancel_rx,
        "ffprobe timed out reading duration",
        "ffprobe failed",
    )
    .await?;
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
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<()> {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    let output_pattern = dir.join("frame_%05d.jpg");
    let filter = format!("fps=1/{interval_secs},scale={width}:-2");
    let mut command = tokio::process::Command::new(ffmpeg_path);
    force_direct_media_network(
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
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
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true),
    );
    let output = wait_command_output_cancelable(
        command,
        FFMPEG_BIF_EXTRACT_TIMEOUT,
        cancel_rx,
        "ffmpeg thumbnail extraction timed out",
        "ffmpeg thumbnail extraction failed",
    )
    .await?;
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

async fn wait_command_output_cancelable(
    mut command: tokio::process::Command,
    timeout: std::time::Duration,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
    timeout_msg: &str,
    io_error_prefix: &str,
) -> AppResult<std::process::Output> {
    if let Some(rx) = cancel_rx {
        let mut rx = rx.clone();
        if *rx.borrow() {
            return Err(AppError::InternalError("BIF extraction cancelled".into()));
        }
        tokio::select! {
            res = tokio::time::timeout(timeout, command.output()) => {
                res.map_err(|_| AppError::InternalError(timeout_msg.into()))?
                    .map_err(|e| AppError::InternalError(format!("{io_error_prefix}: {e}")))
            }
            _ = rx.wait_for(|is_cancelled| *is_cancelled) => {
                // Dropping `command.output()` drops the spawned child, whose
                // `kill_on_drop(true)` terminates FFmpeg/FFprobe immediately.
                Err(AppError::InternalError("BIF extraction cancelled".into()))
            }
        }
    } else {
        tokio::time::timeout(timeout, command.output())
            .await
            .map_err(|_| AppError::InternalError(timeout_msg.into()))?
            .map_err(|e| AppError::InternalError(format!("{io_error_prefix}: {e}")))
    }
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
