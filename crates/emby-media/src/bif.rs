//! Seek-preview BIF archive generation and disk cache reading.
//!
//! Lives in `emby-media` so both API routes and background video preview
//! workers share the exact same implementation without cross-layer coupling.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::{AppError, AppResult};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::{process::media_command, strm::redact_media_urls_in_text};

const DEFAULT_WIDTH: i32 = 320;
const MIN_WIDTH: i32 = 120;
const MAX_WIDTH: i32 = 640;
const DEFAULT_INTERVAL_SECS: u32 = 10;
const MAX_THUMBNAILS: u32 = 720;
const BIF_TAG_METADATA_CONCURRENCY: usize = 16;
const FFPROBE_DURATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const FFMPEG_BIF_EXTRACT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const VULKAN_RETRY_COOLDOWN_SECS: u64 = 300;

static BIF_GENERATION_LOCKS: LazyLock<KeyedAsyncLocks<(i64, i32)>> =
    LazyLock::new(KeyedAsyncLocks::default);
static VULKAN_CLOCK_START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

pub(crate) struct VulkanCooldown {
    retry_after_secs: AtomicU64,
}

impl VulkanCooldown {
    pub(crate) const fn new() -> Self {
        Self {
            retry_after_secs: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_in_cooldown_at(&self, now_secs: u64) -> bool {
        now_secs < self.retry_after_secs.load(Ordering::Relaxed)
    }

    pub(crate) fn record_failure_at(&self, now_secs: u64) {
        self.retry_after_secs.store(
            now_secs.saturating_add(VULKAN_RETRY_COOLDOWN_SECS),
            Ordering::Relaxed,
        );
    }
}

static VULKAN_TONEMAP_COOLDOWN: VulkanCooldown = VulkanCooldown::new();

fn vulkan_monotonic_now_secs() -> u64 {
    // Offset by 1 so `0` always represents "no active failure cooldown".
    VULKAN_CLOCK_START.elapsed().as_secs().saturating_add(1)
}

pub(crate) fn is_vulkan_tonemap_disabled() -> bool {
    VULKAN_TONEMAP_COOLDOWN.is_in_cooldown_at(vulkan_monotonic_now_secs())
}

pub(crate) fn mark_vulkan_tonemap_disabled() {
    VULKAN_TONEMAP_COOLDOWN.record_failure_at(vulkan_monotonic_now_secs());
}

async fn has_vulkan_gpu_node_at(nvidiactl: &Path, dri_dir: &Path) -> bool {
    if tokio::fs::try_exists(nvidiactl).await.unwrap_or(false) {
        return true;
    }
    let Ok(mut entries) = tokio::fs::read_dir(dri_dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("renderD") && name.len() > "renderD".len())
        {
            return true;
        }
    }
    false
}

pub(crate) async fn can_attempt_vulkan_tonemap() -> bool {
    !is_vulkan_tonemap_disabled()
        && has_vulkan_gpu_node_at(Path::new("/dev/nvidiactl"), Path::new("/dev/dri")).await
}

pub(crate) fn is_hdr_video_stream_json(stream: &serde_json::Value) -> bool {
    let field_matches = |key: &str, pred: fn(&str) -> bool| -> bool {
        stream
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|val| pred(&val.to_ascii_lowercase()))
    };

    if field_matches("color_transfer", |trc| {
        matches!(trc, "smpte2084" | "smpte428" | "arib-std-b67")
    }) {
        return true;
    }
    if field_matches("color_primaries", |pri| pri.starts_with("bt2020"))
        || field_matches("color_space", |spc| spc.starts_with("bt2020"))
    {
        return true;
    }
    if field_matches("codec_tag_string", |tag| {
        matches!(tag, "dvh1" | "dvhe" | "dvav" | "dav1")
    }) {
        return true;
    }
    if let Some(side_data) = stream
        .get("side_data_list")
        .and_then(serde_json::Value::as_array)
    {
        for entry in side_data {
            if entry.get("dv_profile").is_some() {
                return true;
            }
            if entry
                .get("side_data_type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|kind| kind.to_ascii_lowercase().contains("dovi"))
            {
                return true;
            }
        }
    }
    false
}

pub(crate) fn ffprobe_json_has_hdr_video(json: &serde_json::Value) -> bool {
    json.get("streams")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|streams| streams.iter().any(is_hdr_video_stream_json))
}

pub(crate) fn vulkan_libplacebo_tonemap_filter(width: i32, prefix: Option<&str>) -> String {
    let core = format!(
        "libplacebo=w={width}:h=-2:colorspace=bt709:color_primaries=bt709:color_trc=iec61966-2-1:range=pc:tonemapping=hable:apply_dolbyvision=1:format=yuvj420p"
    );
    match prefix {
        Some(pre) if !pre.is_empty() => format!("{pre},{core}"),
        _ => core,
    }
}

pub(crate) fn software_zscale_tonemap_filter(width: i32, prefix: Option<&str>) -> String {
    let core = format!(
        "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=pc,format=yuvj420p,scale={width}:-2:in_range=pc:out_range=pc"
    );
    match prefix {
        Some(pre) if !pre.is_empty() => format!("{pre},{core}"),
        _ => core,
    }
}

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
    pub item_id: i64,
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
    item_id: i64,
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

    let lock = BIF_GENERATION_LOCKS.lock_for((params.item_id, width));
    let _guard = lock.lock().await;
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

    let (duration_secs, is_hdr) = match params.run_time_ticks {
        Some(ticks) if ticks > 0 => {
            let secs = ticks as f64 / 10_000_000.0;
            let hdr =
                probe_video_hdr_flag(params.ffprobe_path, params.media_input, params.cancel_rx)
                    .await?;
            (secs, hdr)
        }
        _ => {
            probe_duration_and_hdr(params.ffprobe_path, params.media_input, params.cancel_rx)
                .await?
        }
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
            is_hdr,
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
        // Never remove an existing `index.bif` or `manifest.json` here; both are
        // replaced atomically via `tokio::fs::rename` only after staged extraction succeeds.
        if name.starts_with("frame_") && name.ends_with(".jpg") {
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(AppError::IoError(std::io::Error::new(
                        error.kind(),
                        format!("Cannot remove stale BIF frame {}: {error}", path.display()),
                    )));
                }
            }
        }
    }
    Ok(())
}

async fn probe_video_hdr_flag(
    ffprobe_path: &Path,
    input: &str,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<bool> {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    let mut command = media_command(ffprobe_path);
    command
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-select_streams",
            "v:0",
            "-show_streams",
            input,
        ])
        .stdin(std::process::Stdio::null());
    match wait_command_output_cancelable(
        command,
        FFPROBE_DURATION_TIMEOUT,
        cancel_rx,
        "ffprobe timed out inspecting video stream",
        "ffprobe failed",
    )
    .await
    {
        Ok(output) if output.status.success() => {
            Ok(serde_json::from_slice::<serde_json::Value>(&output.stdout)
                .map(|json| ffprobe_json_has_hdr_video(&json))
                .unwrap_or(false))
        }
        Err(err) if cancel_rx.is_some_and(|rx| *rx.borrow()) => Err(err),
        _ => Ok(false),
    }
}

async fn probe_duration_and_hdr(
    ffprobe_path: &Path,
    input: &str,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<(f64, bool)> {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    let mut command = media_command(ffprobe_path);
    command
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-select_streams",
            "v:0",
            "-show_streams",
            input,
        ])
        .stdin(std::process::Stdio::null());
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
    let duration_secs = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    Ok((duration_secs, ffprobe_json_has_hdr_video(&json)))
}

async fn run_ffmpeg_thumbnail_extract_once(
    ffmpeg_path: &Path,
    input: &str,
    output_pattern: &Path,
    filter: &str,
    use_vulkan: bool,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<std::process::Output> {
    let mut command = media_command(ffmpeg_path);
    command.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    if use_vulkan {
        command.args(["-init_hw_device", "vulkan=vk", "-filter_hw_device", "vk"]);
    }
    command
        .args([
            "-y",
            "-skip_frame",
            "nokey",
            "-i",
            input,
            "-vf",
            filter,
            "-q:v",
            "5",
        ])
        .arg(output_pattern)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    wait_command_output_cancelable(
        command,
        FFMPEG_BIF_EXTRACT_TIMEOUT,
        cancel_rx,
        "ffmpeg thumbnail extraction timed out",
        "ffmpeg thumbnail extraction failed",
    )
    .await
}

fn format_ffmpeg_extract_failure(output: &std::process::Output) -> AppError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = redact_media_urls_in_text(stderr.trim())
        .chars()
        .take(1_000)
        .collect::<String>();
    let detail = (!detail.is_empty()).then(|| format!(": {detail}"));
    AppError::InternalError(format!(
        "ffmpeg thumbnail extraction exited with {}{}",
        output.status,
        detail.unwrap_or_default(),
    ))
}

async fn run_ffmpeg_thumbnail_extract(
    ffmpeg_path: &Path,
    input: &str,
    dir: &Path,
    width: i32,
    interval_secs: u32,
    is_hdr: bool,
    cancel_rx: Option<&tokio::sync::watch::Receiver<bool>>,
) -> AppResult<()> {
    if cancel_rx.is_some_and(|rx| *rx.borrow()) {
        return Err(AppError::InternalError("BIF extraction cancelled".into()));
    }
    let output_pattern = dir.join("frame_%05d.jpg");
    let fps_prefix = format!("fps=1/{interval_secs}");
    let plain_filter = format!("{fps_prefix},scale={width}:-2");

    if !is_hdr {
        let output = run_ffmpeg_thumbnail_extract_once(
            ffmpeg_path,
            input,
            &output_pattern,
            &plain_filter,
            false,
            cancel_rx,
        )
        .await?;
        if !output.status.success() {
            return Err(format_ffmpeg_extract_failure(&output));
        }
        return Ok(());
    }

    let mut vulkan_failed = false;
    if can_attempt_vulkan_tonemap().await {
        let vk_filter = vulkan_libplacebo_tonemap_filter(width, Some(&fps_prefix));
        let vk_out = run_ffmpeg_thumbnail_extract_once(
            ffmpeg_path,
            input,
            &output_pattern,
            &vk_filter,
            true,
            cancel_rx,
        )
        .await?;
        if vk_out.status.success() {
            return Ok(());
        }
        vulkan_failed = true;
        clear_generated_frames(dir).await?;
    }

    let sw_filter = software_zscale_tonemap_filter(width, Some(&fps_prefix));
    let sw_out = run_ffmpeg_thumbnail_extract_once(
        ffmpeg_path,
        input,
        &output_pattern,
        &sw_filter,
        false,
        cancel_rx,
    )
    .await?;
    if sw_out.status.success() {
        if vulkan_failed {
            mark_vulkan_tonemap_disabled();
            tracing::info!("Vulkan libplacebo tonemapping unavailable; cached software fallback");
        }
        return Ok(());
    }

    clear_generated_frames(dir).await?;
    let plain_out = run_ffmpeg_thumbnail_extract_once(
        ffmpeg_path,
        input,
        &output_pattern,
        &plain_filter,
        false,
        cancel_rx,
    )
    .await?;
    if plain_out.status.success() {
        if vulkan_failed {
            mark_vulkan_tonemap_disabled();
            tracing::info!("Vulkan libplacebo tonemapping unavailable; cached fallback");
        }
        return Ok(());
    }

    Err(format_ffmpeg_extract_failure(&plain_out))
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
    use super::*;
    use serde_json::json;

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

    #[test]
    fn detects_hdr10_hlg_bt2020_and_dovi_video_streams_and_builds_filters() {
        assert!(!ffprobe_json_has_hdr_video(&json!({
            "streams": [{
                "color_transfer": "bt709",
                "color_primaries": "bt709",
                "color_space": "bt709"
            }]
        })));
        assert!(ffprobe_json_has_hdr_video(&json!({
            "streams": [{ "color_transfer": "smpte2084" }]
        })));
        assert!(ffprobe_json_has_hdr_video(&json!({
            "streams": [{ "color_transfer": "arib-std-b67" }]
        })));
        assert!(ffprobe_json_has_hdr_video(&json!({
            "streams": [{ "color_primaries": "bt2020" }]
        })));
        assert!(ffprobe_json_has_hdr_video(&json!({
            "streams": [{
                "color_transfer": "bt709",
                "side_data_list": [{ "side_data_type": "DOVI configuration record", "dv_profile": 5 }]
            }]
        })));

        let vk = vulkan_libplacebo_tonemap_filter(320, Some("fps=1/10"));
        assert!(vk.starts_with("fps=1/10,libplacebo=w=320:h=-2:"));
        assert!(!vk.contains("hwupload") && !vk.contains("hwdownload"));
        assert!(vk.contains("range=pc:tonemapping=hable:apply_dolbyvision=1:format=yuvj420p"));
        let sw = software_zscale_tonemap_filter(320, Some("fps=1/10"));
        assert!(sw.starts_with("fps=1/10,zscale=t=linear:npl=100"));
        assert!(sw.contains("zscale=t=bt709:m=bt709:r=pc,format=yuvj420p"));
        assert!(sw.ends_with("scale=320:-2:in_range=pc:out_range=pc"));
    }

    #[tokio::test]
    async fn detects_nvidia_and_any_dri_render_node_and_expires_vulkan_cooldown() {
        let root = std::env::temp_dir().join(format!("linlang-vk-detect-{}", Uuid::new_v4()));
        let nvidiactl = root.join("nvidiactl");
        let dri_dir = root.join("dri");
        tokio::fs::create_dir_all(&dri_dir).await.unwrap();

        assert!(!has_vulkan_gpu_node_at(&nvidiactl, &dri_dir).await);
        tokio::fs::write(dri_dir.join("card0"), b"").await.unwrap();
        assert!(!has_vulkan_gpu_node_at(&nvidiactl, &dri_dir).await);

        // Non-128 render node (e.g. renderD129 on multi-GPU systems) is detected.
        let render129 = dri_dir.join("renderD129");
        tokio::fs::write(&render129, b"").await.unwrap();
        assert!(has_vulkan_gpu_node_at(&nvidiactl, &dri_dir).await);
        tokio::fs::remove_file(&render129).await.unwrap();

        // Headless NVIDIA container with `/dev/nvidiactl` and no `/dev/dri/renderD*` is detected.
        tokio::fs::write(&nvidiactl, b"").await.unwrap();
        assert!(has_vulkan_gpu_node_at(&nvidiactl, &dri_dir).await);

        let cooldown = VulkanCooldown::new();
        assert!(!cooldown.is_in_cooldown_at(1));
        cooldown.record_failure_at(10);
        assert!(cooldown.is_in_cooldown_at(10));
        assert!(cooldown.is_in_cooldown_at(10 + VULKAN_RETRY_COOLDOWN_SECS - 1));
        assert!(!cooldown.is_in_cooldown_at(10 + VULKAN_RETRY_COOLDOWN_SECS));

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_bif_singleflights_passes_skip_frame_nokey_and_preserves_index_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("linlang-bif-test-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let invocations = root.join("invocations.log");

        let fake_ffprobe = root.join("fake-ffprobe.sh");
        tokio::fs::write(
            &fake_ffprobe,
            r#"#!/bin/sh
printf '{"format":{"duration":"20.0"},"streams":[{"color_transfer":"smpte2084"}]}'
"#,
        )
        .await
        .unwrap();
        tokio::fs::set_permissions(&fake_ffprobe, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let fake_ffmpeg = root.join("fake-ffmpeg.sh");
        tokio::fs::write(
            &fake_ffmpeg,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
# Verify -skip_frame nokey appears BEFORE -i
seen_skip=0
for arg in "$@"; do
  if [ "$arg" = "nokey" ]; then seen_skip=1; fi
  if [ "$arg" = "-i" ] && [ "$seen_skip" != "1" ]; then
    echo "missing -skip_frame nokey before -i" >&2
    exit 2
  fi
done
# Simulate Vulkan failure so fallback exercises zscale
case "$*" in
  *libplacebo*) exit 1 ;;
esac
for last in "$@"; do :; done
out_dir="$(dirname "$last")"
sleep 0.05
printf 'jpeg-bytes' > "$out_dir/frame_00001.jpg"
exit 0
"#,
                invocations.display()
            ),
        )
        .await
        .unwrap();
        tokio::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let cache_dir = root.join("cache");
        let run_one = || {
            ensure_bif_asset_for_item(BifGenerateParams {
                cache_dir: &cache_dir,
                ffmpeg_path: &fake_ffmpeg,
                ffprobe_path: &fake_ffprobe,
                item_id: 9001,
                media_input: "/media/hdr.mkv",
                run_time_ticks: None,
                width_px: Some(3840),
                height_px: Some(2160),
                requested_width: Some(320),
                cancel_rx: None,
            })
        };
        let (first, second) = tokio::join!(run_one(), run_one());
        let asset = first.unwrap();
        assert_eq!(
            asset.manifest.thumbnails.len(),
            second.unwrap().manifest.thumbnails.len()
        );
        let log = tokio::fs::read_to_string(&invocations).await.unwrap();
        // Singleflight guarantees only the leader invoked FFmpeg (1 zscale run, or 1 vk + 1 zscale).
        let zscale_runs = log.lines().filter(|l| l.contains("zscale=")).count();
        assert_eq!(
            zscale_runs, 1,
            "expected singleflight 1 zscale extraction, log:\n{log}"
        );

        // Verify an existing `index.bif` is NOT deleted if a regeneration fails (missing manifest).
        let item_dir = cache_dir.join("bif/9001/320");
        tokio::fs::remove_file(item_dir.join("manifest.json"))
            .await
            .unwrap();
        let existing_bif = tokio::fs::read(&asset.bif_path).await.unwrap();
        let failing_ffmpeg = root.join("fail-ffmpeg.sh");
        tokio::fs::write(&failing_ffmpeg, "#!/bin/sh\nexit 1\n")
            .await
            .unwrap();
        tokio::fs::set_permissions(&failing_ffmpeg, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        let failed = ensure_bif_asset_for_item(BifGenerateParams {
            cache_dir: &cache_dir,
            ffmpeg_path: &failing_ffmpeg,
            ffprobe_path: &fake_ffprobe,
            item_id: 9001,
            media_input: "/media/hdr.mkv",
            run_time_ticks: Some(200_000_000),
            width_px: None,
            height_px: None,
            requested_width: Some(320),
            cancel_rx: None,
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(
            tokio::fs::read(&asset.bif_path).await.unwrap(),
            existing_bif,
            "existing index.bif must remain intact when staged extraction fails"
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
    }
}
