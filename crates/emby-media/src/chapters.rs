//! Chapter image extraction — uses ffmpeg to capture frames at chapter timestamps.
//!
//! For each chapter in a video file, seeks to the chapter start time and
//! captures a JPEG thumbnail. Images are saved to the cache directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use emby_core::error::{AppError, AppResult};
use tracing::{debug, info, warn};

use crate::process::force_direct_media_network;

const FFPROBE_TIMEOUT: Duration = Duration::from_secs(60);
const CHAPTER_FRAME_TIMEOUT: Duration = Duration::from_secs(90);

/// A chapter with its start time and optional title.
#[derive(Debug, Clone)]
pub struct ChapterInfo {
    pub index: usize,
    pub title: Option<String>,
    /// Start time in seconds
    pub start_time_secs: f64,
    /// Start time in ticks (100ns units, Emby format)
    pub start_position_ticks: i64,
    /// Path to the extracted thumbnail image (after extraction)
    pub image_path: Option<PathBuf>,
    /// Image tag (hash of the image file)
    pub image_tag: Option<String>,
}

/// Extract chapter information from a media file using ffprobe.
pub async fn probe_chapters(ffprobe_path: &Path, media_path: &Path) -> AppResult<Vec<ChapterInfo>> {
    let mut command = tokio::process::Command::new(ffprobe_path);
    force_direct_media_network(
        command
            .args(["-v", "error", "-print_format", "json", "-show_chapters"])
            .arg(media_path)
            .kill_on_drop(true),
    );
    let output = tokio::time::timeout(FFPROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| AppError::InternalError("ffprobe chapter scan timed out".into()))?
        .map_err(|e| AppError::InternalError(format!("ffprobe failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let message = if detail.is_empty() {
            format!(
                "ffprobe chapter scan exited with status {} for {}",
                output.status,
                media_path.display()
            )
        } else {
            format!(
                "ffprobe chapter scan exited with status {} for {}: {detail}",
                output.status,
                media_path.display()
            )
        };
        return Err(AppError::InternalError(message));
    }

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        AppError::InternalError(format!("ffprobe returned invalid chapter JSON: {error}"))
    })?;

    let chapters = json
        .get("chapters")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default();

    let result = chapters
        .iter()
        .enumerate()
        .map(|(i, ch)| {
            let start_time_secs = ch
                .get("start_time")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);

            let title = ch
                .get("tags")
                .and_then(|t| t.get("title"))
                .and_then(|v| v.as_str())
                .map(String::from);

            // Emby ticks = 100ns units
            let start_position_ticks = (start_time_secs * 10_000_000.0) as i64;

            ChapterInfo {
                index: i,
                title,
                start_time_secs,
                start_position_ticks,
                image_path: None,
                image_tag: None,
            }
        })
        .collect();

    Ok(result)
}

/// Extract thumbnail images for all chapters.
///
/// - `ffmpeg_path`: path to ffmpeg binary
/// - `media_path`: source video file
/// - `cache_dir`: directory to save images (will create `chapters/{item_id}/` subdir)
/// - `item_id`: used to namespace the output directory
#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: split chapter planning and image extraction"
)]
pub async fn extract_chapter_images(
    ffmpeg_path: &Path,
    media_path: &Path,
    ffprobe_path: &Path,
    cache_dir: &Path,
    item_id: i64,
    cancelled: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<Vec<ChapterInfo>> {
    let mut chapters = probe_chapters(ffprobe_path, media_path).await?;

    if chapters.is_empty() {
        return Ok(vec![]);
    }

    // Create output directory
    let out_dir = cache_dir.join("chapters").join(item_id.to_string());
    tokio::fs::create_dir_all(&out_dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create chapter dir: {e}"),
        ))
    })?;

    info!(
        "Extracting {} chapter images for item {item_id}",
        chapters.len()
    );

    for chapter in &mut chapters {
        if cancelled.is_some_and(|rx| *rx.borrow()) {
            info!(
                "Chapter image extraction cancelled for item {item_id}; discarding partial chapter list"
            );
            return Ok(Vec::new());
        }
        let img_path = out_dir.join(format!("chapter_{:04}.jpg", chapter.index));

        // Skip if already exists
        if tokio::fs::try_exists(&img_path).await.map_err(|error| {
            AppError::IoError(std::io::Error::new(
                error.kind(),
                format!(
                    "Cannot inspect chapter image {}: {error}",
                    img_path.display()
                ),
            ))
        })? {
            chapter.image_path = Some(img_path.clone());
            chapter.image_tag = compute_file_tag(&img_path).await;
            continue;
        }

        let seek_time = format!("{:.3}", chapter.start_time_secs);

        let mut command = tokio::process::Command::new(ffmpeg_path);
        force_direct_media_network(
            command
                .args([
                    "-nostdin",
                    // Chapter artwork is generated in the background. A
                    // single decode thread prevents a 4K input from creating
                    // a large decoder-frame queue for each thumbnail.
                    "-threads",
                    "1",
                    "-filter_threads",
                    "1",
                    "-ss",
                    &seek_time,
                    "-i",
                ])
                .arg(media_path)
                .args([
                    "-vframes",
                    "1",
                    "-q:v",
                    "5", // JPEG quality (1=best, 31=worst)
                    "-vf",
                    "scale=320:-1", // 320px wide, maintain aspect
                    "-y",           // overwrite
                ])
                .arg(&img_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true),
        );
        let status = tokio::time::timeout(CHAPTER_FRAME_TIMEOUT, command.status()).await;

        match status {
            Ok(Ok(s)) if s.success() => {
                debug!(
                    "Chapter {}: extracted image at {}s",
                    chapter.index, chapter.start_time_secs
                );
                chapter.image_tag = compute_file_tag(&img_path).await;
                chapter.image_path = Some(img_path.clone());
            }
            Ok(Ok(s)) => {
                warn!("Chapter {}: ffmpeg exited with {s}", chapter.index);
            }
            Ok(Err(e)) => {
                warn!("Chapter {}: ffmpeg error: {e}", chapter.index);
            }
            Err(_) => warn!(
                "Chapter {}: ffmpeg timed out after {}s",
                chapter.index,
                CHAPTER_FRAME_TIMEOUT.as_secs()
            ),
        }
        if chapter.image_path.is_none() {
            // FFmpeg may leave a truncated output behind after an error or
            // forced timeout. Never let the next run mistake it for a valid
            // cached chapter image.
            let _ = tokio::fs::remove_file(&img_path).await;
        }
    }

    let extracted = chapters.iter().filter(|c| c.image_path.is_some()).count();
    info!(
        "Extracted {extracted}/{} chapter images for item {item_id}",
        chapters.len()
    );

    Ok(chapters)
}

/// Compute a simple tag (hash) for a file based on its size and path.
async fn compute_file_tag(path: &Path) -> Option<String> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    if let Ok(meta) = tokio::fs::metadata(path).await {
        meta.len().hash(&mut h);
    }
    Some(format!("{:016x}", h.finish()))
}
