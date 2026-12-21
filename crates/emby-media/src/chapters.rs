//! Chapter image extraction — uses ffmpeg to capture frames at chapter timestamps.
//!
//! For each chapter in a video file, seeks to the chapter start time and
//! captures a JPEG thumbnail. Images are saved to the cache directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use emby_core::error::{AppError, AppResult};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::process::configure_media_process;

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
pub async fn probe_chapters(
    ffprobe_path: &Path,
    media_path: &Path,
    environment: &[(String, String)],
) -> AppResult<Vec<ChapterInfo>> {
    let mut command = tokio::process::Command::new(ffprobe_path);
    configure_media_process(
        command
            .args(["-v", "error", "-print_format", "json", "-show_chapters"])
            .arg(media_path)
            .kill_on_drop(true),
        environment,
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
/// - `interval_secs`: if > 0 and no chapters found, generate thumbnails every N seconds
pub async fn extract_chapter_images(
    ffmpeg_path: &Path,
    media_path: &Path,
    ffprobe_path: &Path,
    environment: &[(String, String)],
    cache_dir: &Path,
    item_id: Uuid,
    interval_secs: Option<u32>,
) -> AppResult<Vec<ChapterInfo>> {
    let mut chapters = probe_chapters(ffprobe_path, media_path, environment).await?;

    // If no chapters and interval_secs is set, generate at regular intervals
    if chapters.is_empty()
        && let Some(interval) = interval_secs
        && interval > 0
    {
        chapters =
            generate_interval_chapters(ffprobe_path, media_path, interval, environment).await?;
    }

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
        configure_media_process(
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
            environment,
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

        // Small delay to avoid hammering the disk
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let extracted = chapters.iter().filter(|c| c.image_path.is_some()).count();
    info!(
        "Extracted {extracted}/{} chapter images for item {item_id}",
        chapters.len()
    );

    Ok(chapters)
}

/// Generate chapter points at regular intervals when no chapters exist.
async fn generate_interval_chapters(
    ffprobe_path: &Path,
    media_path: &Path,
    interval_secs: u32,
    environment: &[(String, String)],
) -> AppResult<Vec<ChapterInfo>> {
    // Get video duration
    let mut command = tokio::process::Command::new(ffprobe_path);
    configure_media_process(
        command
            .args(["-v", "quiet", "-print_format", "json", "-show_format"])
            .arg(media_path)
            .kill_on_drop(true),
        environment,
    );
    let output = tokio::time::timeout(FFPROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| AppError::InternalError("ffprobe duration scan timed out".into()))?
        .map_err(|e| AppError::InternalError(format!("ffprobe failed: {e}")))?;

    if !output.status.success() {
        return Err(AppError::InternalError(format!(
            "ffprobe exited with {} while reading media duration",
            output.status
        )));
    }

    let json: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        AppError::InternalError(format!("ffprobe returned invalid format JSON: {error}"))
    })?;

    let duration_secs = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|d| d.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    if duration_secs <= 0.0 {
        return Ok(vec![]);
    }

    let mut chapters = Vec::new();
    let mut t = 0.0f64;
    let mut i = 0;

    while t < duration_secs {
        chapters.push(ChapterInfo {
            index: i,
            title: None,
            start_time_secs: t,
            start_position_ticks: (t * 10_000_000.0) as i64,
            image_path: None,
            image_tag: None,
        });
        t += interval_secs as f64;
        i += 1;
    }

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
