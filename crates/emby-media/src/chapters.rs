//! Chapter image extraction — uses ffmpeg to capture frames at chapter timestamps.
//!
//! For each chapter in a video file, seeks to the chapter start time and
//! captures a JPEG thumbnail. Images are saved to the cache directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use emby_core::error::{AppError, AppResult};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::bif::{
    can_attempt_vulkan_tonemap, ffprobe_json_has_hdr_video, mark_vulkan_tonemap_disabled,
    software_zscale_tonemap_filter, vulkan_libplacebo_tonemap_filter,
};
use crate::process::media_command;

const FFPROBE_TIMEOUT: Duration = Duration::from_secs(60);
const CHAPTER_FRAME_TIMEOUT: Duration = Duration::from_secs(90);
const CHAPTER_THUMBNAIL_WIDTH: i32 = 320;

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
    probe_chapters_and_hdr(ffprobe_path, media_path)
        .await
        .map(|(chapters, _)| chapters)
}

async fn probe_chapters_and_hdr(
    ffprobe_path: &Path,
    media_path: &Path,
) -> AppResult<(Vec<ChapterInfo>, bool)> {
    let mut command = media_command(ffprobe_path);
    command
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_chapters",
            "-show_streams",
            "-select_streams",
            "v:0",
        ])
        .arg(media_path);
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

    let is_hdr = ffprobe_json_has_hdr_video(&json);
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

    Ok((result, is_hdr))
}

async fn run_chapter_ffmpeg_once(
    ffmpeg_path: &Path,
    media_path: &Path,
    seek_time: &str,
    filter: &str,
    use_vulkan: bool,
    output_path: &Path,
) -> Result<std::process::ExitStatus, String> {
    let mut command = media_command(ffmpeg_path);
    command.args([
        "-nostdin",
        // Chapter artwork is generated in the background. A
        // single decode thread prevents a 4K input from creating
        // a large decoder-frame queue for each thumbnail.
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    if use_vulkan {
        command.args(["-init_hw_device", "vulkan=vk", "-filter_hw_device", "vk"]);
    }
    command
        .args(["-ss", seek_time, "-i"])
        .arg(media_path)
        .args([
            "-vframes", "1", "-q:v", "5", "-vf", filter, "-y", "-f", "image2", "-c:v", "mjpeg",
        ])
        .arg(output_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    match tokio::time::timeout(CHAPTER_FRAME_TIMEOUT, command.status()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(err)) => Err(format!("ffmpeg error: {err}")),
        Err(_) => Err(format!(
            "ffmpeg timed out after {}s",
            CHAPTER_FRAME_TIMEOUT.as_secs()
        )),
    }
}

async fn staged_frame_is_nonempty(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.len() > 0)
}

async fn extract_single_chapter_frame(
    ffmpeg_path: &Path,
    media_path: &Path,
    chapter_index: usize,
    start_time_secs: f64,
    is_hdr: bool,
    img_path: &Path,
) -> bool {
    let seek_time = format!("{start_time_secs:.3}");
    let Some(parent) = img_path.parent() else {
        return false;
    };
    let tmp_path = parent.join(format!(
        ".chapter_{chapter_index:04}.{}.jpg.tmp",
        Uuid::new_v4().simple()
    ));
    let plain_filter = format!("scale={CHAPTER_THUMBNAIL_WIDTH}:-1");

    let succeeded = if !is_hdr {
        match run_chapter_ffmpeg_once(
            ffmpeg_path,
            media_path,
            &seek_time,
            &plain_filter,
            false,
            &tmp_path,
        )
        .await
        {
            Ok(status) if status.success() && staged_frame_is_nonempty(&tmp_path).await => true,
            Ok(status) => {
                warn!("Chapter {chapter_index}: ffmpeg exited with {status}");
                false
            }
            Err(err) => {
                warn!("Chapter {chapter_index}: {err}");
                false
            }
        }
    } else {
        extract_hdr_chapter_frame(
            ffmpeg_path,
            media_path,
            chapter_index,
            &seek_time,
            &plain_filter,
            &tmp_path,
        )
        .await
    };

    if succeeded {
        if tokio::fs::rename(&tmp_path, img_path).await.is_ok() {
            debug!("Chapter {chapter_index}: extracted image at {start_time_secs}s");
            return true;
        }
        let _ = tokio::fs::remove_file(&tmp_path).await;
        false
    } else {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        false
    }
}

async fn extract_hdr_chapter_frame(
    ffmpeg_path: &Path,
    media_path: &Path,
    chapter_index: usize,
    seek_time: &str,
    plain_filter: &str,
    tmp_path: &Path,
) -> bool {
    let mut vulkan_failed = false;
    if can_attempt_vulkan_tonemap().await {
        let vk_filter = vulkan_libplacebo_tonemap_filter(CHAPTER_THUMBNAIL_WIDTH, None);
        if let Ok(status) = run_chapter_ffmpeg_once(
            ffmpeg_path,
            media_path,
            seek_time,
            &vk_filter,
            true,
            tmp_path,
        )
        .await
            && status.success()
            && staged_frame_is_nonempty(tmp_path).await
        {
            return true;
        }
        vulkan_failed = true;
        let _ = tokio::fs::remove_file(tmp_path).await;
    }

    let sw_filter = software_zscale_tonemap_filter(CHAPTER_THUMBNAIL_WIDTH, None);
    if let Ok(status) = run_chapter_ffmpeg_once(
        ffmpeg_path,
        media_path,
        seek_time,
        &sw_filter,
        false,
        tmp_path,
    )
    .await
        && status.success()
        && staged_frame_is_nonempty(tmp_path).await
    {
        if vulkan_failed {
            mark_vulkan_tonemap_disabled();
        }
        return true;
    }
    let _ = tokio::fs::remove_file(tmp_path).await;

    match run_chapter_ffmpeg_once(
        ffmpeg_path,
        media_path,
        seek_time,
        plain_filter,
        false,
        tmp_path,
    )
    .await
    {
        Ok(status) if status.success() && staged_frame_is_nonempty(tmp_path).await => {
            if vulkan_failed {
                mark_vulkan_tonemap_disabled();
            }
            true
        }
        Ok(status) => {
            warn!("Chapter {chapter_index}: ffmpeg exited with {status}");
            false
        }
        Err(err) => {
            warn!("Chapter {chapter_index}: {err}");
            false
        }
    }
}

/// Extract thumbnail images for all chapters.
///
/// - `ffmpeg_path`: path to ffmpeg binary
/// - `media_path`: source video file
/// - `ffprobe_path`: path to ffprobe binary
/// - `cache_dir`: directory to save images (will create `chapters/{item_id}/` subdir)
/// - `item_id`: used to namespace the output directory
pub async fn extract_chapter_images(
    ffmpeg_path: &Path,
    media_path: &Path,
    ffprobe_path: &Path,
    cache_dir: &Path,
    item_id: i64,
    cancelled: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<Vec<ChapterInfo>> {
    let (mut chapters, is_hdr) = probe_chapters_and_hdr(ffprobe_path, media_path).await?;

    if chapters.is_empty() {
        return Ok(vec![]);
    }

    let out_dir = cache_dir.join("chapters").join(item_id.to_string());
    tokio::fs::create_dir_all(&out_dir).await.map_err(|e| {
        AppError::IoError(std::io::Error::new(
            e.kind(),
            format!("Cannot create chapter dir: {e}"),
        ))
    })?;

    info!(
        "Extracting {} chapter images for item {item_id} (hdr={is_hdr})",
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

        if extract_single_chapter_frame(
            ffmpeg_path,
            media_path,
            chapter.index,
            chapter.start_time_secs,
            is_hdr,
            &img_path,
        )
        .await
        {
            chapter.image_tag = compute_file_tag(&img_path).await;
            chapter.image_path = Some(img_path);
        } else {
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

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn single_ffprobe_call_detects_hdr_and_falls_back_from_zscale_to_plain_scale_on_dovi_p5()
    {
        let root = std::env::temp_dir().join(format!("linlang-chapters-hdr-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let probe_log = root.join("probe.log");
        let ffmpeg_log = root.join("ffmpeg.log");

        let fake_ffprobe = root.join("fake-ffprobe.sh");
        tokio::fs::write(
            &fake_ffprobe,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
printf '{{"chapters":[{{"start_time":"5.0","tags":{{"title":"Intro"}}}}],"streams":[{{"side_data_list":[{{"side_data_type":"DOVI configuration record","dv_profile":5}}]}}]}}'
"#,
                probe_log.display()
            ),
        )
        .await
        .unwrap();
        tokio::fs::set_permissions(&fake_ffprobe, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        // Simulate DoVi Profile 5 where both Vulkan and zscale fail, ensuring
        // plain `scale=320:-1` fallback still produces the chapter thumbnail.
        let fake_ffmpeg = root.join("fake-ffmpeg.sh");
        tokio::fs::write(
            &fake_ffmpeg,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
case "$*" in
  *libplacebo*|*zscale=*) exit 1 ;;
esac
for last in "$@"; do :; done
printf 'chapter-jpeg' > "$last"
exit 0
"#,
                ffmpeg_log.display()
            ),
        )
        .await
        .unwrap();
        tokio::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let media_path = root.join("dovi_p5.mp4");
        let cache_dir = root.join("cache");
        let chapters = extract_chapter_images(
            &fake_ffmpeg,
            &media_path,
            &fake_ffprobe,
            &cache_dir,
            77,
            None,
        )
        .await
        .unwrap();

        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].title.as_deref(), Some("Intro"));
        assert!(chapters[0].image_path.as_ref().unwrap().exists());

        let probe_calls = tokio::fs::read_to_string(&probe_log).await.unwrap();
        assert_eq!(probe_calls.lines().count(), 1);
        assert!(probe_calls.contains("-show_chapters") && probe_calls.contains("-show_streams"));

        let ffmpeg_calls = tokio::fs::read_to_string(&ffmpeg_log).await.unwrap();
        assert!(ffmpeg_calls.contains("zscale="));
        assert!(ffmpeg_calls.contains("scale=320:-1"));
        assert!(ffmpeg_calls.contains("-f image2 -c:v mjpeg"));
        assert!(ffmpeg_calls.contains(".jpg.tmp"));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}
