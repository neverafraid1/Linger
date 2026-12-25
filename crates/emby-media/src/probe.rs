//! Media probe engine — extracts technical metadata from media files using ffmpeg-sys-next.
//!
//! All FFI calls are wrapped in `tokio::task::spawn_blocking` to avoid blocking
//! the async runtime. Concurrent probes are limited by a Semaphore.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use emby_core::error::{AppError, AppResult};
use emby_dto::enums::{MediaProtocol, MediaSourceType, MediaStreamType, SubtitleDeliveryMethod};
use emby_dto::media_source::{MediaSourceInfo, MediaStream};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::command::{REMOTE_IO_TIMEOUT_MICROS, supports_rw_timeout};
use crate::strm::MediaSource;
use crate::strm::redact_media_url;

const MAX_MEDIAINFO_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum wall-clock duration allowed for an in-process libavformat probe
/// (covers both local/FUSE/SMB mounts and remote URLs via `AVIOInterruptCB`).
pub const MEDIA_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Returns `true` when `error` originated from our probe interrupt timeout.
pub fn is_probe_timeout_error(error: &AppError) -> bool {
    matches!(
        error,
        AppError::MediaProbeError { reason, .. } if reason.contains("timed out")
    )
}

/// Extracted media information from a probe operation.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub source_info: MediaSourceInfo,
    /// Duration in ticks (100-nanosecond units, same as Emby's RunTimeTicks)
    pub run_time_ticks: Option<i64>,
    /// Detected Dolby Vision profile (if any)
    pub dovi_profile: Option<u8>,
}

fn contains_av_stream(streams: &[MediaStream]) -> bool {
    streams.iter().any(|stream| {
        matches!(
            stream.stream_type,
            Some(MediaStreamType::Video | MediaStreamType::Audio)
        )
    })
}

impl ProbeResult {
    pub fn has_av_stream(&self) -> bool {
        contains_av_stream(&self.source_info.media_streams)
    }

    /// True when the probe result has at least one usable video or audio stream
    /// (and, for local files, a positive byte size). Remote STRM origins may
    /// legitimately omit `Content-Length` or container bitrate, so requiring
    /// them would cause an infinite live re-probe loop.
    pub fn is_complete_for_playback(&self) -> bool {
        if !self.has_av_stream() {
            return false;
        }
        if self.source_info.is_remote {
            true
        } else {
            self.source_info.size.unwrap_or(0) > 0
        }
    }

    /// Convert this technical probe result into database-ready column values
    /// shared by scan ingestion, playback probing, and manual refreshes.
    pub fn to_db_fields(&self) -> emby_core::media_info::ProbedMediaFields {
        let source_info = &self.source_info;
        let video_stream = source_info
            .media_streams
            .iter()
            .find(|stream| stream.stream_type == Some(MediaStreamType::Video));
        let video_codec = video_stream.and_then(|stream| stream.codec.clone());
        let audio_codec = source_info
            .media_streams
            .iter()
            .find(|stream| stream.stream_type == Some(MediaStreamType::Audio))
            .and_then(|stream| stream.codec.clone());
        let has_av_stream = self.has_av_stream();
        let media_streams = serde_json::to_value(&source_info.media_streams)
            .unwrap_or_else(|_| serde_json::json!([]));
        let media_sources = serde_json::json!([
            serde_json::to_value(source_info).unwrap_or_else(|_| serde_json::json!({}))
        ]);

        emby_core::media_info::ProbedMediaFields {
            media_sources,
            media_streams,
            video_codec,
            audio_codec,
            width: video_stream.and_then(|stream| stream.width),
            height: video_stream.and_then(|stream| stream.height),
            frame_rate: video_stream.and_then(|stream| stream.average_frame_rate),
            container: source_info.container.clone(),
            size: source_info.size,
            bitrate: source_info.bitrate,
            run_time_ticks: self.run_time_ticks,
            has_av_stream,
        }
    }
}

/// Caller intent driving unified sidecar lookup, gating, remote throttling,
/// probing, and optional sidecar persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeIntent {
    /// Background library scan (respects remote STRM opt-in, global probe gate,
    /// and shared remote STRM interval pacer).
    Scan,
    /// Interactive client playback (never delayed by background scan gates or
    /// remote STRM batch pacing).
    Playback,
    /// Administrator manual refresh (reads sidecar if enabled, respects global
    /// probe gate).
    ManualRefresh,
    /// Administrator forced refresh (bypasses sidecar cache and always re-probes
    /// live media, then updates persisted sidecar if configured).
    ForceRefresh,
}

/// Media information returned by [`resolve_media_probe`].
#[derive(Debug, Clone)]
pub struct ResolvedProbe {
    pub result: ProbeResult,
}

/// Strategy & resource parameters for [`resolve_media_probe`].
pub struct MediaProbeRequest<'a> {
    pub intent: ProbeIntent,
    pub source: &'a MediaSource,
    pub media_path: Option<&'a Path>,
    pub data_dir: &'a Path,
    pub prefer_sidecar: bool,
    pub persist_mode: emby_core::state::MediaInfoPersistMode,
    pub allow_live_probe: bool,
    pub allow_remote_strm_probe: bool,
    pub remote_strm_interval_ms: u64,
    pub probe_semaphore: &'a Arc<Semaphore>,
    pub background_cpu_budget: Option<&'a Arc<Semaphore>>,
    pub background_probe_gate: Option<&'a Arc<emby_core::concurrency::DynamicGate>>,
    pub remote_strm_throttle: Option<&'a Arc<emby_core::concurrency::RemoteStrmThrottle>>,
    /// Optional scanner-discovered sibling sidecar hint:
    /// - `None`: caller did not pre-scan the directory; probe standard sibling paths.
    /// - `Some(None)`: directory scan proved no sibling sidecar exists (avoids redundant FUSE `stat`s).
    /// - `Some(Some(path))`: exact sibling sidecar discovered during directory walk.
    pub known_sibling_sidecar: Option<Option<&'a Path>>,
    /// Whether to check the central `{data_dir}/mediainfo/...` mirror.
    pub check_central_sidecar: bool,
    /// Pre-known local disk file size (when caller already stat'd the file).
    pub known_local_file_size: Option<i64>,
}

/// Unified media-info resolution pipeline shared by scanner ingestion,
/// on-demand `PlaybackInfo`, and manual metadata refreshes.
pub async fn resolve_media_probe(req: MediaProbeRequest<'_>) -> AppResult<Option<ResolvedProbe>> {
    let resolved_target = req.source.as_ffmpeg_input();

    // 1. Try pre-computed `-mediainfo.json` sidecar unless force-reprobing.
    if req.intent != ProbeIntent::ForceRefresh
        && req.prefer_sidecar
        && let Some(media_path) = req.media_path
        && let Some(sidecar) = probe_mediainfo_sidecar_with_hints(
            media_path,
            &resolved_target,
            req.check_central_sidecar.then_some(req.data_dir),
            req.known_sibling_sidecar,
            req.known_local_file_size,
        )
        .await
    {
        if req.intent != ProbeIntent::Playback || sidecar.is_complete_for_playback() {
            return Ok(Some(ResolvedProbe { result: sidecar }));
        }
        tracing::debug!(
            path = %media_path.display(),
            "Skipping incomplete mediainfo sidecar during PlaybackInfo; falling back to live probe"
        );
    }

    if !req.allow_live_probe {
        return Ok(None);
    }
    if req.intent == ProbeIntent::Scan && req.source.is_remote() && !req.allow_remote_strm_probe {
        return Ok(None);
    }

    // 2. Acquire background concurrency permits BEFORE taking the shared
    // process-wide FFmpeg `probe_semaphore` so waiting/sleeping background
    // scan tasks never starve foreground `PlaybackInfo` probes:
    //   `background_probe_gate` -> remote STRM pacing -> `background_cpu_budget`
    //   (Scan only) -> `probe_semaphore` right before launching FFmpeg.
    let gate_permit = match req.background_probe_gate {
        Some(gate) if req.intent != ProbeIntent::Playback => Some(gate.acquire().await),
        _ => None,
    };
    if req.intent != ProbeIntent::Playback
        && req.source.is_remote()
        && let Some(throttle) = req.remote_strm_throttle
    {
        throttle.pace(req.remote_strm_interval_ms).await;
    }

    // Acquire the shared background CPU budget ONLY for background scan probes
    // and AFTER remote STRM pacing so rate-limit sleeping never occupies a CPU
    // slot. Foreground PlaybackInfo probes always bypass this budget.
    let cpu_permit = match req.background_cpu_budget {
        Some(budget) if req.intent == ProbeIntent::Scan => Some(
            Arc::clone(budget)
                .acquire_owned()
                .await
                .map_err(|_| AppError::InternalError("Background CPU budget closed".into()))?,
        ),
        _ => None,
    };

    let probe_permit = Arc::clone(req.probe_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| AppError::InternalError("Probe semaphore closed".into()))?;

    // Dropping the async caller cannot interrupt a running FFmpeg probe.
    // Move `probe_permit` and `cpu_permit` into `spawn_blocking` so they remain
    // held if the caller is cancelled mid-probe, then drop them immediately
    // once probing completes so follow-up HEAD / sidecar disk I/O does not hold
    // FFmpeg or CPU slots.
    let is_remote = req.source.is_remote();
    let input = resolved_target.clone();
    let (result, (_gate_permit, probe_permit, cpu_permit)) =
        tokio::task::spawn_blocking(move || {
            (
                probe_sync(&input, is_remote),
                (gate_permit, probe_permit, cpu_permit),
            )
        })
        .await
        .map_err(|e| AppError::InternalError(format!("Probe task panicked: {e}")))?;
    drop(probe_permit);
    drop(cpu_permit);
    let mut result = result?;
    complete_probe_metadata(&mut result, &resolved_target, is_remote).await;

    // 3. Persist sanitized `-mediainfo.json` sidecar if enabled.
    if req.persist_mode != emby_core::state::MediaInfoPersistMode::Off
        && let Some(media_path) = req.media_path
        && let Err(error) =
            persist_mediainfo_sidecar(req.persist_mode, req.data_dir, media_path, &result).await
    {
        tracing::warn!(
            path = %media_path.display(),
            %error,
            "Failed to persist mediainfo sidecar after probe"
        );
    }

    Ok(Some(ResolvedProbe { result }))
}

async fn complete_probe_metadata(result: &mut ProbeResult, input: &str, is_remote: bool) {
    if is_remote && result.source_info.size.is_none() {
        result.source_info.size = remote_content_length(input).await;
    }
    if result.source_info.bitrate.is_none()
        && let (Some(size), Some(ticks)) = (result.source_info.size, result.run_time_ticks)
    {
        result.source_info.bitrate = estimate_bitrate_from_size_and_ticks(size, ticks);
    }
}

async fn remote_content_length(url: &str) -> Option<i64> {
    // Probes can be triggered in batches after a scan. Reuse keep-alive
    // connections rather than opening a new TCP/TLS connection for every
    // fallback HEAD request; the media source is persisted after a successful
    // probe, so this remains one lightweight metadata request per item.
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .ok()
    });
    let client = client.as_ref()?;
    let response = client.head(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
}

fn normalize_codec_name(name: &str) -> &str {
    match name.to_ascii_lowercase().as_str() {
        "dca" => "dts",
        "pgssub" | "hdmv_pgs_subtitle" => "PGSSUB",
        _ => name,
    }
}

fn set_embedded_subtitle_delivery(stream: &mut MediaStream) {
    let codec = stream.codec.as_deref().unwrap_or_default();
    let supported = crate::subtitle::embedded_delivery_extension(codec).is_some();
    stream.delivery_method = Some(SubtitleDeliveryMethod::Embed);
    stream.supports_external_stream = supported;
    stream.is_text_subtitle_stream =
        supported || matches!(codec.to_ascii_lowercase().as_str(), "ttml" | "smi" | "sami");
}

fn channel_layout_label(channels: Option<i32>) -> Option<String> {
    match channels? {
        1 => Some("mono".into()),
        2 => Some("stereo".into()),
        6 => Some("5.1".into()),
        8 => Some("7.1".into()),
        _ => None,
    }
}

const AV_PROFILE_AAC_MAIN: std::ffi::c_int = 0;
const AV_PROFILE_AAC_LOW: std::ffi::c_int = 1;
const AV_PROFILE_AAC_SSR: std::ffi::c_int = 2;
const AV_PROFILE_AAC_LTP: std::ffi::c_int = 3;
const AV_PROFILE_AAC_HE: std::ffi::c_int = 4;
const AV_PROFILE_AAC_LD: std::ffi::c_int = 22;
const AV_PROFILE_AAC_HE_V2: std::ffi::c_int = 28;
const AV_PROFILE_AAC_ELD: std::ffi::c_int = 38;
const AV_PROFILE_MPEG2_AAC_LOW: std::ffi::c_int = 128;
const AV_PROFILE_MPEG2_AAC_HE: std::ffi::c_int = 131;

const AV_PROFILE_DTS: std::ffi::c_int = 20;
const AV_PROFILE_DTS_ES: std::ffi::c_int = 30;
const AV_PROFILE_DTS_96_24: std::ffi::c_int = 40;
const AV_PROFILE_DTS_HD_HRA: std::ffi::c_int = 50;
const AV_PROFILE_DTS_HD_MA: std::ffi::c_int = 60;
const AV_PROFILE_DTS_HD_MA_X: std::ffi::c_int = 61;
const AV_PROFILE_DTS_HD_MA_IMAX: std::ffi::c_int = 62;
const AV_PROFILE_DTS_EXPRESS: std::ffi::c_int = 70;

const AV_PROFILE_H264_CONSTRAINED: std::ffi::c_int = 1 << 9;
const AV_PROFILE_H264_BASELINE: std::ffi::c_int = 66;
const AV_PROFILE_H264_CONSTRAINED_BASELINE: std::ffi::c_int =
    AV_PROFILE_H264_BASELINE | AV_PROFILE_H264_CONSTRAINED;
const AV_PROFILE_H264_MAIN: std::ffi::c_int = 77;
const AV_PROFILE_H264_HIGH: std::ffi::c_int = 100;
const AV_PROFILE_H264_HIGH_10: std::ffi::c_int = 110;
const AV_PROFILE_H264_HIGH_422: std::ffi::c_int = 122;
const AV_PROFILE_H264_HIGH_444: std::ffi::c_int = 144;
const AV_PROFILE_H264_HIGH_444_PREDICTIVE: std::ffi::c_int = 244;

const AV_PROFILE_HEVC_MAIN: std::ffi::c_int = 1;
const AV_PROFILE_HEVC_MAIN_10: std::ffi::c_int = 2;

const AAC_CODEC_ID_RAW: std::ffi::c_int =
    ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_AAC as std::ffi::c_int;
const DTS_CODEC_ID_RAW: std::ffi::c_int =
    ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_DTS as std::ffi::c_int;
const H264_CODEC_ID_RAW: std::ffi::c_int =
    ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_H264 as std::ffi::c_int;
const HEVC_CODEC_ID_RAW: std::ffi::c_int =
    ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_HEVC as std::ffi::c_int;
const NONE_CODEC_ID_RAW: std::ffi::c_int =
    ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_NONE as std::ffi::c_int;

#[cfg(test)]
fn audio_profile_name(
    codec_id: ffmpeg_sys_next::AVCodecID,
    profile: std::ffi::c_int,
) -> Option<&'static str> {
    audio_profile_name_raw(codec_id as std::ffi::c_int, profile)
}

fn audio_profile_name_raw(
    codec_id: std::ffi::c_int,
    profile: std::ffi::c_int,
) -> Option<&'static str> {
    match codec_id {
        AAC_CODEC_ID_RAW => match profile {
            AV_PROFILE_AAC_MAIN => Some("Main"),
            AV_PROFILE_AAC_LOW => Some("LC"),
            AV_PROFILE_AAC_SSR => Some("SSR"),
            AV_PROFILE_AAC_LTP => Some("LTP"),
            AV_PROFILE_AAC_HE => Some("HE-AAC"),
            AV_PROFILE_AAC_HE_V2 => Some("HE-AACv2"),
            AV_PROFILE_AAC_LD => Some("LD"),
            AV_PROFILE_AAC_ELD => Some("ELD"),
            AV_PROFILE_MPEG2_AAC_LOW => Some("MPEG-2 LC"),
            AV_PROFILE_MPEG2_AAC_HE => Some("MPEG-2 HE-AAC"),
            _ => None,
        },
        DTS_CODEC_ID_RAW => match profile {
            AV_PROFILE_DTS_HD_MA => Some("DTS-HD MA"),
            AV_PROFILE_DTS_HD_MA_X | AV_PROFILE_DTS_HD_MA_IMAX => Some("DTS:X"),
            AV_PROFILE_DTS_HD_HRA => Some("DTS-HD HRA"),
            AV_PROFILE_DTS_ES => Some("DTS-ES"),
            AV_PROFILE_DTS_96_24 => Some("DTS 96/24"),
            AV_PROFILE_DTS_EXPRESS => Some("DTS Express"),
            AV_PROFILE_DTS => Some("DTS"),
            _ => None,
        },
        _ => None,
    }
}

fn audio_bit_depth_raw(codec_id: std::ffi::c_int, profile: std::ffi::c_int) -> Option<i32> {
    if codec_id == DTS_CODEC_ID_RAW
        && matches!(
            profile,
            AV_PROFILE_DTS_HD_MA | AV_PROFILE_DTS_HD_MA_X | AV_PROFILE_DTS_HD_MA_IMAX
        )
    {
        Some(24)
    } else {
        None
    }
}

fn video_profile_name_raw(
    codec_id: std::ffi::c_int,
    profile: std::ffi::c_int,
) -> Option<&'static str> {
    match codec_id {
        H264_CODEC_ID_RAW => match profile {
            AV_PROFILE_H264_BASELINE => Some("Baseline"),
            AV_PROFILE_H264_CONSTRAINED_BASELINE => Some("Constrained Baseline"),
            AV_PROFILE_H264_MAIN => Some("Main"),
            AV_PROFILE_H264_HIGH => Some("High"),
            AV_PROFILE_H264_HIGH_10 => Some("High 10"),
            AV_PROFILE_H264_HIGH_422 => Some("High 4:2:2"),
            AV_PROFILE_H264_HIGH_444 | AV_PROFILE_H264_HIGH_444_PREDICTIVE => {
                Some("High 4:4:4 Predictive")
            }
            _ => None,
        },
        HEVC_CODEC_ID_RAW => match profile {
            AV_PROFILE_HEVC_MAIN => Some("Main"),
            AV_PROFILE_HEVC_MAIN_10 => Some("Main 10"),
            _ => None,
        },
        _ => None,
    }
}

fn codec_level(level: i32) -> Option<f64> {
    (level > 0).then_some(level as f64)
}

fn pixel_bit_depth(pixel_format: &str) -> Option<i32> {
    let lower = pixel_format.to_ascii_lowercase();
    if lower.contains("p16") {
        Some(16)
    } else if lower.contains("p14") {
        Some(14)
    } else if lower.contains("p12") {
        Some(12)
    } else if lower.contains("p10") {
        Some(10)
    } else if lower.ends_with('p') || lower.contains("yuv420") || lower.contains("yuvj420") {
        Some(8)
    } else {
        None
    }
}

fn pixel_format_bit_depth(pix_fmt: std::ffi::c_int) -> Option<i32> {
    if pix_fmt < 0 {
        return None;
    }
    unsafe extern "C" {
        // `AVCodecParameters::format` stores `enum AVPixelFormat` as a C `int`.
        // Binding the parameter as `c_int` avoids transmuting arbitrary integers
        // into Rust's `AVPixelFormat` enum; `av_pix_fmt_desc_get` bounds-checks
        // and returns NULL for unknown/invalid values.
        #[link_name = "av_pix_fmt_desc_get"]
        fn av_pix_fmt_desc_get_raw(
            pix_fmt: std::ffi::c_int,
        ) -> *const ffmpeg_sys_next::AVPixFmtDescriptor;
    }
    // SAFETY: `av_pix_fmt_desc_get` returns either NULL or a pointer to a
    // static `AVPixFmtDescriptor` whose `name` is a static NUL-terminated string.
    unsafe {
        let desc = av_pix_fmt_desc_get_raw(pix_fmt);
        let name_ptr = desc.as_ref()?.name;
        if name_ptr.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(name_ptr)
            .to_str()
            .ok()
            .and_then(pixel_bit_depth)
    }
}

/// Read a C `enum` field through a raw pointer as `c_int` without materializing
/// a Rust `enum` value or `&AVCodecParameters` reference (corrupt container VUI
/// bytes such as H.273 8-bit color codes 0..=255 can exceed `ffmpeg-sys-next`
/// enum variants).
unsafe fn read_c_enum_as_int<T>(field_ptr: *const T) -> std::ffi::c_int {
    const {
        assert!(
            std::mem::size_of::<T>() == std::mem::size_of::<std::ffi::c_int>(),
            "FFmpeg C enum size must match c_int"
        );
    }
    // SAFETY: Caller passes the address of a 4-byte C enum field inside a valid
    // FFmpeg struct; reading as `c_int` avoids Rust enum discriminant UB.
    unsafe { field_ptr.cast::<std::ffi::c_int>().read_unaligned() }
}

unsafe fn known_color_label(ptr: *const std::ffi::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller passes the result of `av_color_*_name`, which is either NULL
    // or a static NUL-terminated ASCII string.
    let name = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str().ok()?;
    (!name.is_empty()
        && !name.eq_ignore_ascii_case("unknown")
        && !name.eq_ignore_ascii_case("reserved"))
    .then(|| name.to_string())
}

unsafe fn populate_video_stream_params(
    ms: &mut MediaStream,
    params: *const ffmpeg_sys_next::AVCodecParameters,
) {
    if params.is_null() {
        return;
    }
    unsafe extern "C" {
        #[link_name = "av_color_transfer_name"]
        fn av_color_transfer_name_raw(color_trc: std::ffi::c_int) -> *const std::ffi::c_char;
        #[link_name = "av_color_primaries_name"]
        fn av_color_primaries_name_raw(primaries: std::ffi::c_int) -> *const std::ffi::c_char;
        #[link_name = "av_color_space_name"]
        fn av_color_space_name_raw(space: std::ffi::c_int) -> *const std::ffi::c_char;
        #[link_name = "av_color_range_name"]
        fn av_color_range_name_raw(range: std::ffi::c_int) -> *const std::ffi::c_char;
    }
    // SAFETY: `params` is a valid non-null `AVCodecParameters` pointer. All C enum
    // fields are read as raw `c_int` via `addr_of!` without creating `&AVCodecParameters`,
    // and FFmpeg's `av_color_*_name` functions bounds-check `(unsigned)val < NB`.
    unsafe {
        let width = (*params).width;
        let height = (*params).height;
        let codec_id = read_c_enum_as_int(std::ptr::addr_of!((*params).codec_id));
        let profile = (*params).profile;
        let level = (*params).level;
        let format = (*params).format;
        let bits_per_raw_sample = (*params).bits_per_raw_sample;
        let color_trc = read_c_enum_as_int(std::ptr::addr_of!((*params).color_trc));
        let color_primaries = read_c_enum_as_int(std::ptr::addr_of!((*params).color_primaries));
        let color_space = read_c_enum_as_int(std::ptr::addr_of!((*params).color_space));
        let color_range = read_c_enum_as_int(std::ptr::addr_of!((*params).color_range));

        ms.width = (width > 0).then_some(width);
        ms.height = (height > 0).then_some(height);
        ms.profile = video_profile_name_raw(codec_id, profile).map(str::to_string);
        ms.level = codec_level(level);
        ms.bit_depth = pixel_format_bit_depth(format)
            .or_else(|| (bits_per_raw_sample > 0).then_some(bits_per_raw_sample));
        ms.color_transfer = known_color_label(av_color_transfer_name_raw(color_trc));
        ms.color_primaries = known_color_label(av_color_primaries_name_raw(color_primaries));
        ms.color_space = known_color_label(av_color_space_name_raw(color_space));
        ms.color_range = known_color_label(av_color_range_name_raw(color_range));
    }
}

unsafe fn populate_audio_stream_params(
    ms: &mut MediaStream,
    params: *const ffmpeg_sys_next::AVCodecParameters,
) {
    if params.is_null() {
        return;
    }
    // SAFETY: `params` is a valid non-null `AVCodecParameters` pointer; `codec_id`
    // is read as raw `c_int` without forming `&AVCodecParameters`.
    unsafe {
        let nb_channels = (*params).ch_layout.nb_channels;
        let sample_rate = (*params).sample_rate;
        let codec_id = read_c_enum_as_int(std::ptr::addr_of!((*params).codec_id));
        let profile = (*params).profile;
        let bits_per_raw_sample = (*params).bits_per_raw_sample;

        ms.channels = (nb_channels > 0).then_some(nb_channels);
        ms.sample_rate = (sample_rate > 0).then_some(sample_rate);
        ms.channel_layout = channel_layout_label(ms.channels);
        ms.profile = audio_profile_name_raw(codec_id, profile).map(str::to_string);
        ms.bit_depth = audio_bit_depth_raw(codec_id, profile)
            .or_else(|| (bits_per_raw_sample > 0).then_some(bits_per_raw_sample));
    }
}

fn estimate_bitrate_from_size_and_ticks(size_bytes: i64, run_time_ticks: i64) -> Option<i32> {
    if size_bytes <= 0 || run_time_ticks <= 0 {
        return None;
    }
    // 1 second = 10_000_000 ticks; bits/sec = size_bytes * 8 * 10_000_000 / run_time_ticks
    let bits_per_sec = (size_bytes as i128)
        .checked_mul(80_000_000)?
        .checked_div(run_time_ticks as i128)?;
    (bits_per_sec > 0)
        .then(|| i32::try_from(bits_per_sec).ok())
        .flatten()
}

/// Derive Emby's `VideoRange` (`"HDR"` / `"SDR"`), `VideoRangeType`, and
/// `ExtendedVideoType` from color transfer characteristics and Dolby Vision profile.
fn apply_video_range_classification(ms: &mut MediaStream, dovi_profile: Option<u8>) {
    if let Some(p) = dovi_profile {
        ms.video_range = Some("HDR".into());
        ms.video_range_type = Some(format!("DoviProfile{p}"));
        ms.extended_video_type = Some(emby_dto::enums::ExtendedVideoTypes::DolbyVision);
        return;
    }
    let transfer = ms
        .color_transfer
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match transfer.as_str() {
        "smpte2084" | "smpte428" => {
            ms.video_range = Some("HDR".into());
            ms.video_range_type = Some("HDR10".into());
            ms.extended_video_type = Some(emby_dto::enums::ExtendedVideoTypes::Hdr10);
        }
        "arib-std-b67" => {
            ms.video_range = Some("HDR".into());
            ms.video_range_type = Some("HLG".into());
            ms.extended_video_type = Some(emby_dto::enums::ExtendedVideoTypes::HyperLogGamma);
        }
        _ => {
            ms.video_range = Some("SDR".into());
            ms.video_range_type = Some("SDR".into());
        }
    }
}

struct AvDictionary {
    ptr: *mut ffmpeg_sys_next::AVDictionary,
}

impl AvDictionary {
    fn new() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        let (Ok(c_key), Ok(c_val)) = (std::ffi::CString::new(key), std::ffi::CString::new(value))
        else {
            return;
        };
        // SAFETY: `self.ptr` is null or a valid `AVDictionary`; `av_dict_set` copies both C strings.
        unsafe {
            ffmpeg_sys_next::av_dict_set(&mut self.ptr, c_key.as_ptr(), c_val.as_ptr(), 0);
        }
    }

    fn as_mut_ptr(&mut self) -> *mut *mut ffmpeg_sys_next::AVDictionary {
        &mut self.ptr
    }
}

impl Drop for AvDictionary {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` is owned by `Self` and freed once on drop.
            unsafe {
                ffmpeg_sys_next::av_dict_free(&mut self.ptr);
            }
        }
    }
}

unsafe fn dict_get_str<'a>(
    dict: *const ffmpeg_sys_next::AVDictionary,
    key: &std::ffi::CStr,
) -> Option<&'a str> {
    if dict.is_null() {
        return None;
    }
    // SAFETY: `dict` is borrowed from a valid `AVStream` and `key` is NUL-terminated.
    unsafe {
        let entry = ffmpeg_sys_next::av_dict_get(dict, key.as_ptr(), std::ptr::null(), 0);
        if entry.is_null() || (*entry).value.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr((*entry).value).to_str().ok()
    }
}

struct ProbeInterruptState {
    deadline: std::time::Instant,
    timed_out: std::sync::atomic::AtomicBool,
}

unsafe extern "C" fn probe_interrupt_callback(opaque: *mut std::ffi::c_void) -> std::ffi::c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `opaque` points to a heap-pinned `ProbeInterruptState` that outlives
    // the `AVFormatContext` and is only dropped after `avformat_close_input`.
    let state = unsafe { &*opaque.cast::<ProbeInterruptState>() };
    if std::time::Instant::now() >= state.deadline {
        state
            .timed_out
            .store(true, std::sync::atomic::Ordering::Relaxed);
        1
    } else {
        0
    }
}

struct AvFormatInput {
    ctx: *mut ffmpeg_sys_next::AVFormatContext,
    _interrupt: Box<ProbeInterruptState>,
}

impl AvFormatInput {
    fn open(
        input: &str,
        error_path: &str,
        timeout: std::time::Duration,
        mut options: Option<AvDictionary>,
    ) -> AppResult<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let c_input = std::ffi::CString::new(input).map_err(|_| AppError::MediaProbeError {
            path: error_path.to_string(),
            reason: "Invalid media path: interior NUL byte".into(),
        })?;

        let interrupt = Box::new(ProbeInterruptState {
            deadline: std::time::Instant::now() + timeout,
            timed_out: AtomicBool::new(false),
        });

        // SAFETY: `avformat_alloc_context` allocates a fresh context; on `avformat_open_input`
        // failure FFmpeg frees `ctx` and sets it to NULL. `interrupt` remains at a stable heap
        // address inside `Self` until after `avformat_close_input` runs in `Drop`.
        unsafe {
            let mut ctx = ffmpeg_sys_next::avformat_alloc_context();
            if ctx.is_null() {
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason: "avformat_alloc_context returned null".into(),
                });
            }
            (*ctx).interrupt_callback.callback = Some(probe_interrupt_callback);
            (*ctx).interrupt_callback.opaque = std::ptr::from_ref(&*interrupt)
                .cast_mut()
                .cast::<std::ffi::c_void>();

            let dict_ptr = options
                .as_mut()
                .map_or(std::ptr::null_mut(), AvDictionary::as_mut_ptr);
            let open_rc = ffmpeg_sys_next::avformat_open_input(
                &mut ctx,
                c_input.as_ptr(),
                std::ptr::null(),
                dict_ptr,
            );
            if open_rc < 0 {
                if !ctx.is_null() {
                    ffmpeg_sys_next::avformat_free_context(ctx);
                }
                let err_msg = ffmpeg_error_string(open_rc);
                let reason = if interrupt.timed_out.load(Ordering::Relaxed) {
                    format!(
                        "Media probe timed out after {}s ({err_msg})",
                        timeout.as_secs().max(1)
                    )
                } else {
                    format!("Cannot open media: {err_msg}")
                };
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason,
                });
            }

            let guard = Self {
                ctx,
                _interrupt: interrupt,
            };
            let info_rc =
                ffmpeg_sys_next::avformat_find_stream_info(guard.ctx, std::ptr::null_mut());
            if info_rc < 0 {
                let err_msg = ffmpeg_error_string(info_rc);
                let reason = if guard._interrupt.timed_out.load(Ordering::Relaxed) {
                    format!(
                        "Media probe timed out after {}s ({err_msg})",
                        timeout.as_secs().max(1)
                    )
                } else {
                    format!("Cannot read stream info: {err_msg}")
                };
                return Err(AppError::MediaProbeError {
                    path: error_path.to_string(),
                    reason,
                });
            }
            Ok(guard)
        }
    }
}

impl Drop for AvFormatInput {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: `self.ctx` was opened by `avformat_open_input` and is closed once here
            // before `self._interrupt` drops.
            unsafe {
                ffmpeg_sys_next::avformat_close_input(&mut self.ctx);
            }
        }
    }
}

fn ffmpeg_error_string(err: std::ffi::c_int) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: `buf` is a 128-byte stack buffer passed with its exact capacity.
    let rc = unsafe { ffmpeg_sys_next::av_strerror(err, buf.as_mut_ptr(), buf.len()) };
    if rc == 0 {
        // SAFETY: `av_strerror` guarantees NUL termination when returning 0.
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("AVERROR({err})")
    }
}

fn ensure_ffmpeg_network_initialized(error_path: &str) -> AppResult<()> {
    static NETWORK_INIT: OnceLock<Result<(), std::ffi::c_int>> = OnceLock::new();
    let res = *NETWORK_INIT.get_or_init(|| {
        // SAFETY: `avformat_network_init` is thread-safe and initialized once per process.
        let rc = unsafe { ffmpeg_sys_next::avformat_network_init() };
        if rc < 0 { Err(rc) } else { Ok(()) }
    });
    res.map_err(|rc| AppError::MediaProbeError {
        path: error_path.to_string(),
        reason: format!("ffmpeg network init failed: {}", ffmpeg_error_string(rc)),
    })
}

fn codec_name_for_raw_id(codec_id: std::ffi::c_int) -> Option<String> {
    if codec_id == NONE_CODEC_ID_RAW || codec_id < 0 {
        return None;
    }
    unsafe extern "C" {
        #[link_name = "avcodec_get_name"]
        fn avcodec_get_name_raw(id: std::ffi::c_int) -> *const std::ffi::c_char;
    }
    // SAFETY: `avcodec_get_name` performs a static descriptor lookup and returns
    // `"unknown_codec"` for unrecognized integer IDs without opening a decoder.
    let raw = unsafe {
        let ptr = avcodec_get_name_raw(codec_id);
        if ptr.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(ptr).to_str().ok()?
    };
    if raw.is_empty() || raw == "none" || raw == "unknown_codec" {
        return None;
    }
    Some(normalize_codec_name(raw).to_string())
}

fn rational_frame_rate(rate: ffmpeg_sys_next::AVRational) -> Option<f32> {
    (rate.den > 0 && rate.num > 0).then(|| rate.num as f32 / rate.den as f32)
}

/// Synchronous probe implementation — runs in a blocking thread.
fn probe_sync(input: &str, force_direct_http: bool) -> AppResult<ProbeResult> {
    probe_sync_with_timeout(input, force_direct_http, MEDIA_PROBE_TIMEOUT)
}

fn probe_sync_with_timeout(
    input: &str,
    force_direct_http: bool,
    timeout: std::time::Duration,
) -> AppResult<ProbeResult> {
    use ffmpeg_sys_next::AVMediaType;

    let error_path = if force_direct_http {
        redact_media_url(input)
    } else {
        input.to_string()
    };

    ensure_ffmpeg_network_initialized(&error_path)?;

    // Attach an `AVIOInterruptCB` deadline to every probe (local, FUSE, SMB,
    // and remote HTTP/RTSP) so a stalled mount or unresponsive remote endpoint
    // aborts cleanly and releases both the blocking thread and probe permit.
    let options = if force_direct_http {
        let mut dict = AvDictionary::new();
        dict.set("http_proxy", "");
        // libavformat otherwise permits an infinite network read timeout.
        // A dead STRM origin would permanently occupy both a blocking thread
        // and one of the process-wide probe permits.
        if supports_rw_timeout(input) {
            dict.set("rw_timeout", REMOTE_IO_TIMEOUT_MICROS);
            dict.set("timeout", REMOTE_IO_TIMEOUT_MICROS);
        } else if matches!(media_protocol_for_input(input), MediaProtocol::Rtsp) {
            dict.set("timeout", REMOTE_IO_TIMEOUT_MICROS);
        }
        Some(dict)
    } else {
        None
    };

    let format_input = AvFormatInput::open(input, &error_path, timeout, options)?;
    let ctx = format_input.ctx;

    let mut streams: Vec<MediaStream> = Vec::new();
    let mut dovi_profile: Option<u8> = None;

    // SAFETY: `ctx` is an open, initialized `AVFormatContext` valid for the lifetime of `format_input`.
    let raw_streams: &[*mut ffmpeg_sys_next::AVStream] = unsafe {
        let nb = (*ctx).nb_streams as usize;
        if nb == 0 || (*ctx).streams.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts((*ctx).streams, nb)
        }
    };

    let attached_pic_flag = ffmpeg_sys_next::AV_DISPOSITION_ATTACHED_PIC as std::ffi::c_int;
    let default_flag = ffmpeg_sys_next::AV_DISPOSITION_DEFAULT as std::ffi::c_int;
    let forced_flag = ffmpeg_sys_next::AV_DISPOSITION_FORCED as std::ffi::c_int;

    for (stream_idx, &stream_ptr) in raw_streams.iter().enumerate() {
        if stream_ptr.is_null() {
            continue;
        }
        // SAFETY: `stream_ptr` is a non-null element of `ctx->streams`.
        let (codecpar_ptr, disposition, metadata_ptr, avg_rate, r_rate) = unsafe {
            (
                (*stream_ptr).codecpar.cast_const(),
                (*stream_ptr).disposition,
                (*stream_ptr).metadata.cast_const(),
                (*stream_ptr).avg_frame_rate,
                (*stream_ptr).r_frame_rate,
            )
        };
        if codecpar_ptr.is_null() {
            continue;
        }
        // SAFETY: `codecpar_ptr` belongs to `stream_ptr`; reading enum fields as
        // raw `c_int` avoids Rust enum validity UB on corrupt container headers.
        let (codec_type_raw, codec_id_raw) = unsafe {
            (
                read_c_enum_as_int(std::ptr::addr_of!((*codecpar_ptr).codec_type)),
                read_c_enum_as_int(std::ptr::addr_of!((*codecpar_ptr).codec_id)),
            )
        };

        const VIDEO_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_VIDEO as std::ffi::c_int;
        const AUDIO_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_AUDIO as std::ffi::c_int;
        const SUBTITLE_TYPE: std::ffi::c_int =
            AVMediaType::AVMEDIA_TYPE_SUBTITLE as std::ffi::c_int;
        const ATTACHMENT_TYPE: std::ffi::c_int =
            AVMediaType::AVMEDIA_TYPE_ATTACHMENT as std::ffi::c_int;
        const DATA_TYPE: std::ffi::c_int = AVMediaType::AVMEDIA_TYPE_DATA as std::ffi::c_int;

        let stream_type = match codec_type_raw {
            VIDEO_TYPE => MediaStreamType::Video,
            AUDIO_TYPE => MediaStreamType::Audio,
            SUBTITLE_TYPE => MediaStreamType::Subtitle,
            ATTACHMENT_TYPE => MediaStreamType::Attachment,
            DATA_TYPE => MediaStreamType::Data,
            _ => MediaStreamType::Unknown,
        };

        if (disposition & attached_pic_flag) != 0
            || matches!(
                stream_type,
                MediaStreamType::Data | MediaStreamType::Unknown
            )
        {
            continue;
        }

        let mut ms = MediaStream {
            index: stream_idx as i32,
            stream_type: Some(stream_type.clone()),
            codec: codec_name_for_raw_id(codec_id_raw),
            is_default: (disposition & default_flag) != 0,
            is_forced: (disposition & forced_flag) != 0,
            ..Default::default()
        };

        match stream_type {
            MediaStreamType::Video => {
                // SAFETY: `codecpar_ptr` is non-null and owned by `stream_ptr`.
                unsafe { populate_video_stream_params(&mut ms, codecpar_ptr) };
                ms.average_frame_rate = rational_frame_rate(avg_rate);
                ms.real_frame_rate = rational_frame_rate(r_rate);

                // Check FFmpeg coded side data (`AV_PKT_DATA_DOVI_CONF`) first,
                // falling back to stream metadata tag `dv_profile`.
                let detected_dv = detect_dovi_profile_from_codecpar(codecpar_ptr).or_else(|| {
                    // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
                    unsafe { dict_get_str(metadata_ptr, c"dv_profile") }
                        .and_then(|dv| dv.parse::<u8>().ok())
                });
                if let Some(p) = detected_dv {
                    dovi_profile = Some(p);
                }
                apply_video_range_classification(&mut ms, detected_dv);
            }
            MediaStreamType::Audio => {
                // SAFETY: `codecpar_ptr` is non-null and owned by `stream_ptr`.
                unsafe { populate_audio_stream_params(&mut ms, codecpar_ptr) };
            }
            MediaStreamType::Subtitle => {
                set_embedded_subtitle_delivery(&mut ms);
            }
            MediaStreamType::Attachment => {
                // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
                ms.title = unsafe { dict_get_str(metadata_ptr, c"filename") }.map(String::from);
                ms.display_title = ms.title.clone();
            }
            _ => {}
        }

        // SAFETY: `metadata_ptr` belongs to `stream_ptr` for this iteration.
        unsafe {
            if let Some(lang) = dict_get_str(metadata_ptr, c"language") {
                ms.language = Some(lang.to_string());
            }
            if let Some(title) = dict_get_str(metadata_ptr, c"title") {
                ms.title = Some(title.to_string());
            }
        }

        streams.push(ms);
    }

    // Duration: ffmpeg AV_TIME_BASE = 1,000,000 (microseconds)
    // Emby ticks = 100 nanoseconds → multiply by 10
    let (duration_us, raw_bit_rate, container) = unsafe {
        let format_name = if !(*ctx).iformat.is_null() && !(*(*ctx).iformat).name.is_null() {
            std::ffi::CStr::from_ptr((*(*ctx).iformat).name)
                .to_str()
                .unwrap_or("")
        } else {
            ""
        };
        (
            (*ctx).duration,
            (*ctx).bit_rate,
            format_name.split(',').next().unwrap_or("").to_string(),
        )
    };
    let run_time_ticks = (duration_us > 0)
        .then(|| duration_us.checked_mul(10))
        .flatten();

    let size = if force_direct_http {
        // Read byte length directly from the already-opened libavformat
        // AVIOContext so remote STRM probes avoid an extra HTTP HEAD request.
        unsafe {
            let pb = (*ctx).pb;
            if !pb.is_null() {
                let s = ffmpeg_sys_next::avio_size(pb);
                (s > 0).then_some(s)
            } else {
                None
            }
        }
    } else {
        // runtime-guard: allow-blocking(spawn_blocking-media-probe)
        std::fs::metadata(input)
            .ok()
            .and_then(|metadata| i64::try_from(metadata.len()).ok())
    };

    let bitrate = if raw_bit_rate > 0 {
        i32::try_from(raw_bit_rate).ok()
    } else {
        size.zip(run_time_ticks)
            .and_then(|(s, ticks)| estimate_bitrate_from_size_and_ticks(s, ticks))
    };

    let source_info = MediaSourceInfo {
        id: Some(generate_source_id(input)),
        path: Some(input.to_string()),
        protocol: Some(media_protocol_for_input(input)),
        source_type: Some(MediaSourceType::Default),
        container: Some(container),
        size,
        is_remote: force_direct_http,
        run_time_ticks,
        bitrate,
        media_streams: streams,
        supports_transcoding: true,
        supports_direct_stream: true,
        supports_direct_play: true,
        supports_probing: true,
        ..Default::default()
    };

    Ok(ProbeResult {
        source_info,
        run_time_ticks,
        dovi_profile,
    })
}

/// Read `AVDOVIDecoderConfigurationRecord.dv_profile` (byte offset 2) from
/// FFmpeg's `AVCodecParameters::coded_side_data` (`AV_PKT_DATA_DOVI_CONF`).
fn detect_dovi_profile_from_codecpar(
    codecpar: *const ffmpeg_sys_next::AVCodecParameters,
) -> Option<u8> {
    // SAFETY: Caller passes a valid `AVCodecParameters` pointer (or null). We
    // bounds-check `nb_coded_side_data`, pointer nullability, and side-data byte
    // length (`>= 3` for `dv_version_major`, `dv_version_minor`, `dv_profile`)
    // before reading byte 2.
    unsafe {
        if codecpar.is_null() {
            return None;
        }
        let count = (*codecpar).nb_coded_side_data;
        let side_data = (*codecpar).coded_side_data;
        if count <= 0 || side_data.is_null() {
            return None;
        }
        let entries = std::slice::from_raw_parts(side_data, count as usize);
        for entry in entries {
            if entry.type_ == ffmpeg_sys_next::AVPacketSideDataType::AV_PKT_DATA_DOVI_CONF
                && !entry.data.is_null()
                && entry.size >= 3
            {
                return Some(*entry.data.add(2));
            }
        }
        None
    }
}

fn media_protocol_for_input(input: &str) -> MediaProtocol {
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        MediaProtocol::Http
    } else if lower.starts_with("rtmp://") {
        MediaProtocol::Rtmp
    } else if lower.starts_with("rtsp://") {
        MediaProtocol::Rtsp
    } else {
        MediaProtocol::File
    }
}

/// Generate a deterministic source ID from the input path/URL.
fn generate_source_id(input: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    input.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Return candidate sibling `-mediainfo.json` sidecar paths for any media file
/// (`.strm` or local/mounted video file).
pub fn mediainfo_sidecar_candidates(media_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = media_path.parent() else {
        return Vec::new();
    };
    let mut candidates = Vec::with_capacity(3);
    if let Some(stem) = media_path.file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        candidates.push(parent.join(format!("{stem}-mediainfo.json")));
        candidates.push(parent.join(format!("{stem}.mediainfo.json")));
    }
    if let Some(file_name) = media_path.file_name().and_then(|s| s.to_str())
        && !file_name.is_empty()
    {
        candidates.push(parent.join(format!("{file_name}-mediainfo.json")));
    }
    candidates
}

fn is_strm_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
}

/// Build the central mirrored `-mediainfo.json` path under `{data_dir}/mediainfo/...`
/// for a media or `.strm` path, stripping root/parent traversal segments.
pub fn central_mediainfo_sidecar_path(data_dir: &Path, media_path: &Path) -> Option<PathBuf> {
    let stem = media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())?;
    let mut out = data_dir.join("mediainfo");
    if let Some(parent) = media_path.parent() {
        for component in parent.components() {
            if let std::path::Component::Normal(segment) = component {
                out.push(segment);
            }
        }
    }
    out.push(format!("{stem}-mediainfo.json"));
    Some(out)
}

/// Attempt to load pre-computed technical media info from a sibling
/// `-mediainfo.json` sidecar or the central `{data_dir}/mediainfo/...` mirror
/// without opening or probing the media target.
///
/// Supports StrmAssistant root-array `[ { "MediaSourceInfo": ... } ]`,
/// Emby `MediaSources` / `MediaSourceInfo` JSON, and raw `ffprobe` JSON.
/// For local non-`.strm` video files, verifies that the cached byte size matches
/// the current file size on disk so replaced files are automatically re-probed.
pub async fn probe_mediainfo_sidecar(
    media_path: &Path,
    resolved_target: &str,
    central_data_dir: Option<&Path>,
) -> Option<ProbeResult> {
    probe_mediainfo_sidecar_with_hints(media_path, resolved_target, central_data_dir, None, None)
        .await
}

async fn sidecar_io<T>(operation: impl Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    tokio::time::timeout(std::time::Duration::from_secs(15), operation)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "MediaInfo I/O timed out"))?
}

async fn read_mediainfo_sidecar(candidate: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;

    let meta = tokio::fs::metadata(candidate).await?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_MEDIAINFO_SIDECAR_BYTES {
        tracing::warn!(
            path = %candidate.display(),
            bytes = meta.len(),
            "Ignoring invalid mediainfo sidecar file"
        );
        return Ok(None);
    }
    let file = tokio::fs::File::open(candidate).await?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_MEDIAINFO_SIDECAR_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok((bytes.len() as u64 <= MAX_MEDIAINFO_SIDECAR_BYTES).then_some(bytes))
}

async fn local_media_size(path: &Path) -> std::io::Result<Option<i64>> {
    let meta = tokio::fs::metadata(path).await?;
    Ok(i64::try_from(meta.len())
        .ok()
        .filter(|size| meta.is_file() && *size > 0))
}

fn collect_mediainfo_candidates(
    media_path: &Path,
    central_data_dir: Option<&Path>,
    known_sibling_sidecar: Option<Option<&Path>>,
) -> Vec<std::path::PathBuf> {
    let mut candidates = match known_sibling_sidecar {
        Some(Some(path)) => vec![path.to_path_buf()],
        Some(None) => Vec::new(),
        None => mediainfo_sidecar_candidates(media_path),
    };
    if let Some(data_dir) = central_data_dir
        && let Some(central) = central_mediainfo_sidecar_path(data_dir, media_path)
        && !candidates.contains(&central)
    {
        candidates.push(central);
    }
    candidates
}

enum SidecarReadOutcome {
    Bytes(Vec<u8>),
    Skip,
    TimedOut,
}

async fn read_mediainfo_candidate(candidate: &Path) -> SidecarReadOutcome {
    match sidecar_io(read_mediainfo_sidecar(candidate)).await {
        Ok(Some(bytes)) => SidecarReadOutcome::Bytes(bytes),
        Ok(None) => SidecarReadOutcome::Skip,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            tracing::warn!(path = %candidate.display(), %error, "Sidecar read timed out");
            SidecarReadOutcome::TimedOut
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SidecarReadOutcome::Skip,
        Err(error) => {
            tracing::warn!(
                path = %candidate.display(),
                %error,
                "Failed to read mediainfo sidecar"
            );
            SidecarReadOutcome::Skip
        }
    }
}

/// Hint-aware variant of [`probe_mediainfo_sidecar`] used by directory scanners
/// to avoid redundant `stat` syscalls on FUSE / cloud-drive mounts when the
/// directory walk already determined which sibling sidecar (if any) exists.
pub async fn probe_mediainfo_sidecar_with_hints(
    media_path: &Path,
    resolved_target: &str,
    central_data_dir: Option<&Path>,
    known_sibling_sidecar: Option<Option<&Path>>,
    known_local_file_size: Option<i64>,
) -> Option<ProbeResult> {
    let candidates =
        collect_mediainfo_candidates(media_path, central_data_dir, known_sibling_sidecar);
    if candidates.is_empty() {
        return None;
    }

    let is_strm = is_strm_path(media_path);
    let mut local_disk_size = known_local_file_size.filter(|size| *size > 0);
    let mut local_size_checked = is_strm || local_disk_size.is_some();

    for candidate in candidates {
        let raw = match read_mediainfo_candidate(&candidate).await {
            SidecarReadOutcome::Bytes(bytes) => bytes,
            SidecarReadOutcome::Skip => continue,
            SidecarReadOutcome::TimedOut => return None,
        };
        let result = match parse_mediainfo_sidecar(&raw, resolved_target) {
            Ok(result) => result,
            Err(reason) => {
                tracing::warn!(
                    path = %candidate.display(),
                    %reason,
                    "Ignoring invalid mediainfo sidecar; falling back to probe"
                );
                continue;
            }
        };
        if !local_size_checked {
            local_size_checked = true;
            local_disk_size = match sidecar_io(local_media_size(media_path)).await {
                Ok(size) => size,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return None,
                Err(_) => None,
            };
        }
        if let (Some(disk_size), Some(cached_size)) = (
            local_disk_size,
            result.source_info.size.filter(|size| *size > 0),
        ) && disk_size != cached_size
        {
            tracing::debug!(
                path = %candidate.display(),
                disk_size,
                cached_size,
                "Ignoring stale mediainfo sidecar after local file size change"
            );
            continue;
        }
        return Some(result);
    }
    None
}

/// Remove any centrally mirrored `-mediainfo.json` sidecar for `media_path`
/// under `{data_dir}/mediainfo/...` (e.g. when a file is replaced or deleted).
pub async fn delete_central_mediainfo_sidecar(data_dir: &Path, media_path: &Path) {
    let Some(path) = central_mediainfo_sidecar_path(data_dir, media_path) else {
        return;
    };
    if let Err(error) = sidecar_io(tokio::fs::remove_file(&path)).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %path.display(),
            %error,
            "Failed to remove stale central mediainfo sidecar"
        );
    }
}

/// Atomically persist a probed `ProbeResult` as a StrmAssistant-compatible
/// `-mediainfo.json` file (`[{ "MediaSourceInfo": { ... } }]`).
pub async fn persist_mediainfo_sidecar(
    mode: emby_core::state::MediaInfoPersistMode,
    data_dir: &Path,
    media_path: &Path,
    probe_result: &ProbeResult,
) -> Result<Option<PathBuf>, std::io::Error> {
    use emby_core::state::MediaInfoPersistMode;
    use tokio::io::AsyncWriteExt;

    if mode == MediaInfoPersistMode::Off {
        return Ok(None);
    }

    if !probe_result.has_av_stream() {
        return Ok(None);
    }

    let target = match mode {
        MediaInfoPersistMode::Off => return Ok(None),
        MediaInfoPersistMode::Central => {
            let Some(path) = central_mediainfo_sidecar_path(data_dir, media_path) else {
                return Ok(None);
            };
            if let Some(parent) = path.parent() {
                sidecar_io(tokio::fs::create_dir_all(parent)).await?;
            }
            path
        }
        MediaInfoPersistMode::Alongside => {
            let Some(parent) = media_path.parent() else {
                return Ok(None);
            };
            let Some(stem) = media_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            parent.join(format!("{stem}-mediainfo.json"))
        }
    };

    // Never persist raw remote STRM URLs (which may contain expiring signed
    // query tokens or embedded credentials) into `-mediainfo.json` files.
    // On read, `parse_emby_media_source_sidecar` always binds `path` and
    // `protocol` from the live `resolved_target`.
    let mut sanitized_source = probe_result.source_info.clone();
    sanitized_source.path = Some(media_path.to_string_lossy().into_owned());
    sanitized_source.protocol = Some(MediaProtocol::File);
    sanitized_source.is_remote = is_strm_path(media_path);

    let payload = serde_json::json!([{
        "MediaSourceInfo": &sanitized_source
    }]);
    let bytes = serde_json::to_vec_pretty(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mediainfo.json");
    let temporary_path = target.with_file_name(format!(
        ".{file_name}.linlang-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let write_result = sidecar_io(async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&temporary_path, &target).await
    })
    .await;

    if let Err(error) = write_result {
        let _ = sidecar_io(tokio::fs::remove_file(&temporary_path)).await;
        return Err(error);
    }

    Ok(Some(target))
}

/// Parse a StrmAssistant `[ { "MediaSourceInfo": ... } ]`, Emby
/// `MediaSources`/`MediaSourceInfo`, or `ffprobe` JSON sidecar into a
/// normalized `ProbeResult`.
pub fn parse_mediainfo_sidecar(raw: &[u8], resolved_target: &str) -> Result<ProbeResult, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("invalid JSON: {error}"))?;

    if let Some(array) = value.as_array() {
        let first = array
            .first()
            .ok_or_else(|| "mediainfo sidecar array is empty".to_string())?;
        if let Some(inner) = first.get("MediaSourceInfo") {
            return parse_emby_media_source_sidecar(inner, resolved_target);
        }
        if first.get("MediaStreams").is_some() {
            return parse_emby_media_source_sidecar(first, resolved_target);
        }
        return Err(
            "unrecognized mediainfo array entry (expected MediaSourceInfo or MediaStreams)"
                .to_string(),
        );
    }

    let object = value
        .as_object()
        .ok_or_else(|| "mediainfo sidecar root must be a JSON object or array".to_string())?;

    if let Some(inner) = object.get("MediaSourceInfo") {
        return parse_emby_media_source_sidecar(inner, resolved_target);
    }
    if let Some(sources) = object.get("MediaSources").and_then(Value::as_array) {
        let first = sources
            .first()
            .ok_or_else(|| "MediaSources array is empty".to_string())?;
        return parse_emby_media_source_sidecar(first, resolved_target);
    }
    if object.contains_key("MediaStreams") {
        return parse_emby_media_source_sidecar(&value, resolved_target);
    }
    if object.get("streams").and_then(Value::as_array).is_some() {
        return parse_ffprobe_json_sidecar(&value, resolved_target);
    }

    Err("unrecognized mediainfo sidecar schema (expected MediaSourceInfo, MediaSources, MediaStreams, or ffprobe streams)".to_string())
}

fn parse_emby_media_source_sidecar(
    value: &Value,
    resolved_target: &str,
) -> Result<ProbeResult, String> {
    let mut source_info: MediaSourceInfo = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid Emby MediaSourceInfo: {error}"))?;
    if !contains_av_stream(&source_info.media_streams) {
        return Err("Emby MediaSourceInfo contains no video or audio streams".to_string());
    }

    let protocol = media_protocol_for_input(resolved_target);
    let is_remote = !matches!(protocol, MediaProtocol::File);
    source_info.id = Some(generate_source_id(resolved_target));
    source_info.path = Some(resolved_target.to_string());
    source_info.protocol = Some(protocol);
    source_info.source_type = Some(MediaSourceType::Default);
    source_info.is_remote = is_remote;
    source_info.supports_transcoding = true;
    source_info.supports_direct_stream = true;
    source_info.supports_direct_play = true;
    source_info.supports_probing = true;

    let dovi_profile = source_info.media_streams.iter().find_map(|stream| {
        stream
            .video_range_type
            .as_deref()
            .and_then(|v| v.strip_prefix("DoviProfile"))
            .and_then(|v| v.parse::<u8>().ok())
    });
    let run_time_ticks = source_info.run_time_ticks.filter(|ticks| *ticks > 0);
    source_info.run_time_ticks = run_time_ticks;

    Ok(ProbeResult {
        source_info,
        run_time_ticks,
        dovi_profile,
    })
}

fn disposition_flag(disposition: Option<&Map<String, Value>>, key: &str) -> bool {
    disposition
        .and_then(|flags| flags.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0
}

fn strict_i32_field(obj: &Map<String, Value>, key: &str) -> Option<i32> {
    i32::try_from(obj.get(key)?.as_i64()?).ok()
}

fn nonempty_str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn parse_ffprobe_json_sidecar(value: &Value, resolved_target: &str) -> Result<ProbeResult, String> {
    let raw_streams = value
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| "ffprobe sidecar missing streams array".to_string())?;
    let format = value.get("format").and_then(Value::as_object);

    let mut streams = Vec::new();
    let mut dovi_profile: Option<u8> = None;

    for (fallback_idx, entry) in raw_streams.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let disposition = obj.get("disposition").and_then(Value::as_object);
        if disposition_flag(disposition, "attached_pic") {
            continue;
        }
        let stream_type = match obj.get("codec_type").and_then(Value::as_str) {
            Some("video") => MediaStreamType::Video,
            Some("audio") => MediaStreamType::Audio,
            Some("subtitle") => MediaStreamType::Subtitle,
            _ => continue,
        };
        let mut ms = MediaStream {
            index: strict_i32_field(obj, "index").unwrap_or(fallback_idx as i32),
            stream_type: Some(stream_type.clone()),
            codec: nonempty_str_field(obj, "codec_name")
                .map(|c| normalize_codec_name(c).to_string()),
            is_default: disposition_flag(disposition, "default"),
            is_forced: disposition_flag(disposition, "forced"),
            ..Default::default()
        };

        if let Some(tags) = obj.get("tags").and_then(Value::as_object) {
            ms.language = nonempty_str_field(tags, "language").map(str::to_string);
            ms.title = nonempty_str_field(tags, "title").map(str::to_string);
        }

        match stream_type {
            MediaStreamType::Video => {
                ms.width = strict_i32_field(obj, "width");
                ms.height = strict_i32_field(obj, "height");
                ms.profile = nonempty_str_field(obj, "profile").map(str::to_string);
                ms.level = strict_i32_field(obj, "level").and_then(codec_level);
                ms.bit_depth = obj
                    .get("bits_per_raw_sample")
                    .and_then(json_as_i32)
                    .filter(|depth| *depth > 0)
                    .or_else(|| {
                        obj.get("pix_fmt")
                            .and_then(Value::as_str)
                            .and_then(pixel_bit_depth)
                    });
                ms.color_transfer = obj
                    .get("color_transfer")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_primaries = obj
                    .get("color_primaries")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_space = obj
                    .get("color_space")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_range = obj
                    .get("color_range")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.average_frame_rate = obj
                    .get("avg_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(parse_ffprobe_rate);
                ms.real_frame_rate = obj
                    .get("r_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(parse_ffprobe_rate);
                let mut stream_dovi = None;
                if let Some(side_data) = obj.get("side_data_list").and_then(Value::as_array) {
                    for entry in side_data {
                        if let Some(p) = entry
                            .get("dv_profile")
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok())
                        {
                            dovi_profile = Some(p);
                            stream_dovi = Some(p);
                            break;
                        }
                    }
                }
                apply_video_range_classification(&mut ms, stream_dovi);
            }
            MediaStreamType::Audio => {
                ms.channels = strict_i32_field(obj, "channels");
                ms.sample_rate = obj.get("sample_rate").and_then(json_as_i32);
                ms.channel_layout = nonempty_str_field(obj, "channel_layout")
                    .map(str::to_string)
                    .or_else(|| channel_layout_label(ms.channels));
                ms.profile = nonempty_str_field(obj, "profile").map(str::to_string);
                ms.bit_rate = obj.get("bit_rate").and_then(json_as_i32);
            }
            MediaStreamType::Subtitle => {
                set_embedded_subtitle_delivery(&mut ms);
            }
            _ => {}
        }

        streams.push(ms);
    }

    if !contains_av_stream(&streams) {
        return Err("ffprobe sidecar contains no video or audio streams".to_string());
    }

    let duration_secs = format
        .and_then(|f| f.get("duration"))
        .and_then(json_as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.0);
    let run_time_ticks = duration_secs.map(|secs| (secs * 10_000_000.0).round() as i64);
    let size = format
        .and_then(|f| f.get("size"))
        .and_then(json_as_i64)
        .filter(|bytes| *bytes > 0);
    let bitrate = format
        .and_then(|f| f.get("bit_rate"))
        .and_then(json_as_i32)
        .filter(|bps| *bps > 0)
        .or_else(|| {
            let (Some(bytes), Some(secs)) = (size, duration_secs) else {
                return None;
            };
            let estimated = ((bytes as f64) * 8.0 / secs).round();
            (estimated > 0.0 && estimated <= i32::MAX as f64).then_some(estimated as i32)
        });
    let container = format
        .and_then(|f| f.get("format_name"))
        .and_then(Value::as_str)
        .and_then(|name| name.split(',').next())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let protocol = media_protocol_for_input(resolved_target);
    let is_remote = !matches!(protocol, MediaProtocol::File);
    let source_info = MediaSourceInfo {
        id: Some(generate_source_id(resolved_target)),
        path: Some(resolved_target.to_string()),
        protocol: Some(protocol),
        source_type: Some(MediaSourceType::Default),
        container,
        size,
        is_remote,
        run_time_ticks,
        bitrate,
        media_streams: streams,
        supports_transcoding: true,
        supports_direct_stream: true,
        supports_direct_play: true,
        supports_probing: true,
        ..Default::default()
    };

    Ok(ProbeResult {
        source_info,
        run_time_ticks,
        dovi_profile,
    })
}

fn parse_ffprobe_rate(raw: &str) -> Option<f32> {
    if let Some((num, den)) = raw.split_once('/') {
        let num = num.trim().parse::<f64>().ok()?;
        let den = den.trim().parse::<f64>().ok()?;
        if den > 0.0 && num > 0.0 {
            return Some((num / den) as f32);
        }
        return None;
    }
    raw.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn json_as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn json_as_i32(value: &Value) -> Option<i32> {
    json_as_i64(value).and_then(|v| i32::try_from(v).ok())
}

fn json_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OwnedCodecParameters(*mut ffmpeg_sys_next::AVCodecParameters);

    impl OwnedCodecParameters {
        fn new() -> Self {
            // SAFETY: `avcodec_parameters_alloc` returns a zero/default-initialized struct or NULL.
            let ptr = unsafe { ffmpeg_sys_next::avcodec_parameters_alloc() };
            assert!(!ptr.is_null(), "avcodec_parameters_alloc returned null");
            Self(ptr)
        }

        fn as_ptr(&self) -> *const ffmpeg_sys_next::AVCodecParameters {
            self.0
        }

        fn as_mut_ptr(&mut self) -> *mut ffmpeg_sys_next::AVCodecParameters {
            self.0
        }
    }

    impl Drop for OwnedCodecParameters {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `avcodec_parameters_alloc`.
                unsafe {
                    ffmpeg_sys_next::avcodec_parameters_free(&mut self.0);
                }
            }
        }
    }

    #[test]
    fn preserves_aac_lc_profile_and_positive_video_levels() {
        assert_eq!(
            audio_profile_name(
                ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_AAC,
                AV_PROFILE_AAC_LOW
            ),
            Some("LC")
        );
        assert_eq!(
            audio_profile_name(
                ffmpeg_sys_next::AVCodecID::AV_CODEC_ID_DTS,
                AV_PROFILE_DTS_HD_MA_X
            ),
            Some("DTS:X")
        );
        assert_eq!(codec_level(41), Some(41.0));
        assert_eq!(codec_level(0), None);
    }

    #[test]
    fn source_id_is_deterministic() {
        let id1 = generate_source_id("/media/movie.mkv");
        let id2 = generate_source_id("/media/movie.mkv");
        assert_eq!(id1, id2);
    }

    #[test]
    fn source_id_differs_for_different_paths() {
        let id1 = generate_source_id("/media/a.mkv");
        let id2 = generate_source_id("/media/b.mkv");
        assert_ne!(id1, id2);
    }

    #[test]
    fn sidecar_candidates_include_stem_and_full_filename_variants() {
        let strm = mediainfo_sidecar_candidates(Path::new("/media/三体.strm"));
        assert_eq!(
            strm,
            vec![
                PathBuf::from("/media/三体-mediainfo.json"),
                PathBuf::from("/media/三体.mediainfo.json"),
                PathBuf::from("/media/三体.strm-mediainfo.json"),
            ]
        );
    }

    #[test]
    fn parses_emby_media_sources_sidecar_json() {
        let raw = br#"{
            "MediaSources": [{
                "Container": "mkv",
                "Size": 1234567890,
                "Bitrate": 15000000,
                "RunTimeTicks": 72000000000,
                "MediaStreams": [
                    { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160, "VideoRangeType": "DoviProfile8" },
                    { "Index": 1, "Type": "Audio", "Codec": "eac3", "Channels": 6, "Language": "chi" }
                ]
            }]
        }"#;
        let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/movie.mkv").unwrap();
        assert_eq!(parsed.run_time_ticks, Some(72_000_000_000));
        assert_eq!(parsed.dovi_profile, Some(8));
        assert_eq!(parsed.source_info.size, Some(1_234_567_890));
        assert_eq!(parsed.source_info.bitrate, Some(15_000_000));
        assert!(parsed.source_info.is_remote);
        assert_eq!(parsed.source_info.protocol, Some(MediaProtocol::Http));
        assert_eq!(parsed.source_info.media_streams.len(), 2);
    }

    #[test]
    fn ffprobe_sidecar_preserves_field_types_and_fallbacks() -> Result<(), String> {
        let raw = br#"{"streams": [
            {"codec_type": "video", "disposition": {"attached_pic": 1}},
            {"codec_type": "video", "index": "9", "width": "1920", "height": 2147483648,
             "level": "41", "profile": "", "tags": {"language": " "},
             "disposition": {"attached_pic": "1", "default": -1, "forced": "1"}},
            {"codec_type": "audio", "channels": 2, "sample_rate": "48000", "channel_layout": ""}
        ]}"#;
        let parsed = parse_mediainfo_sidecar(raw, "/media/movie.mkv")?;
        let [video, audio] = parsed.source_info.media_streams.as_slice() else {
            panic!("expected video and audio without cover art");
        };
        assert_eq!(video.index, 1);
        assert_eq!((video.width, video.height, video.level), (None, None, None));
        assert!(video.profile.is_none());
        assert_eq!(video.language.as_deref(), Some(" "));
        assert!(video.is_default && !video.is_forced);
        assert_eq!(audio.sample_rate, Some(48_000));
        assert_eq!(audio.channel_layout.as_deref(), Some("stereo"));
        assert!(parsed.has_av_stream());
        assert!(!parsed.is_complete_for_playback());
        Ok(())
    }

    #[test]
    fn parses_ffprobe_json_sidecar_and_computes_ticks_and_dovi() {
        let raw = r#"{
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "profile": "Main 10",
                    "width": 3840,
                    "height": 2160,
                    "pix_fmt": "yuv420p10le",
                    "avg_frame_rate": "24000/1001",
                    "disposition": { "default": 1, "forced": 0 },
                    "side_data_list": [{ "dv_profile": 5 }]
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "dca",
                    "channels": 6,
                    "sample_rate": "48000",
                    "tags": { "language": "zh" }
                },
                {
                    "index": 2,
                    "codec_type": "subtitle",
                    "codec_name": "subrip",
                    "tags": { "language": "chi", "title": "简体中文" }
                }
            ],
            "format": {
                "format_name": "matroska,webm",
                "duration": "3600.5",
                "size": "4500000000",
                "bit_rate": "10000000"
            }
        }"#
        .as_bytes();
        let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/ep.mkv").unwrap();
        assert_eq!(parsed.run_time_ticks, Some(36_005_000_000));
        assert_eq!(parsed.dovi_profile, Some(5));
        assert_eq!(parsed.source_info.container.as_deref(), Some("matroska"));
        assert_eq!(parsed.source_info.size, Some(4_500_000_000));
        assert_eq!(parsed.source_info.bitrate, Some(10_000_000));
        assert_eq!(parsed.source_info.media_streams.len(), 3);
        assert_eq!(parsed.source_info.media_streams[0].bit_depth, Some(10));
        assert_eq!(
            parsed.source_info.media_streams[1].codec.as_deref(),
            Some("dts")
        );
        assert!(parsed.source_info.media_streams[2].is_text_subtitle_stream);
    }

    #[tokio::test]
    async fn probe_strm_mediainfo_sidecar_reads_sibling_file_and_ignores_corrupt() {
        let dir = std::env::temp_dir().join(format!(
            "linlang-strm-sidecar-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let strm_path = dir.join("Demo (2024).strm");
        std::fs::write(&strm_path, "https://cdn.example.invalid/demo.mkv").unwrap();
        let sidecar_path = dir.join("Demo (2024)-mediainfo.json");

        std::fs::write(&sidecar_path, "{broken json").unwrap();
        assert!(
            probe_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv", None)
                .await
                .is_none()
        );

        std::fs::write(
            &sidecar_path,
            r#"{"format":{"format_name":"mp4","duration":"120.0","size":"120000000","bit_rate":"8000000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}]}"#,
        )
        .unwrap();
        let loaded =
            probe_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv", None)
                .await
                .expect("valid sidecar should parse");
        assert_eq!(loaded.run_time_ticks, Some(1_200_000_000));
        assert_eq!(loaded.source_info.media_streams[0].width, Some(1920));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_strm_assistant_array_sidecar_format_and_sanitizes_central_path() {
        let raw = br#"[{
            "MediaSourceInfo": {
                "Container": "mkv",
                "Size": 987654321,
                "Bitrate": 12000000,
                "RunTimeTicks": 54000000000,
                "MediaStreams": [
                    { "Index": 0, "Type": "Video", "Codec": "hevc", "Width": 3840, "Height": 2160 }
                ]
            }
        }]"#;
        let parsed = parse_mediainfo_sidecar(raw, "https://cdn.example.invalid/movie.mkv").unwrap();
        assert_eq!(parsed.run_time_ticks, Some(54_000_000_000));
        assert_eq!(parsed.source_info.size, Some(987_654_321));
        assert_eq!(parsed.source_info.media_streams[0].width, Some(3840));

        let central = central_mediainfo_sidecar_path(
            Path::new("/data"),
            Path::new("/../../CloudNAS/Movies/Inception (2010)/Inception.strm"),
        )
        .unwrap();
        assert_eq!(
            central,
            PathBuf::from(
                "/data/mediainfo/CloudNAS/Movies/Inception (2010)/Inception-mediainfo.json"
            )
        );
    }

    #[tokio::test]
    async fn persist_mediainfo_sidecar_roundtrips_central_and_alongside_and_invalidates_stale_local()
     {
        use emby_core::state::MediaInfoPersistMode;

        let root = std::env::temp_dir().join(format!(
            "linlang-mediainfo-persist-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("data");
        let media_dir = root.join("media");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();

        let mkv_path = media_dir.join("Movie (2025).mkv");
        std::fs::write(&mkv_path, vec![0u8; 4096]).unwrap();
        let strm_path = media_dir.join("Remote (2025).strm");
        std::fs::write(&strm_path, "https://cdn.example.invalid/remote.mkv").unwrap();

        let sample = parse_mediainfo_sidecar(
            br#"{"MediaSources":[{"Container":"mkv","Size":4096,"Bitrate":8000000,"RunTimeTicks":60000000000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"h264","Width":1920,"Height":1080}]}]}"#,
            mkv_path.to_str().unwrap(),
        )
        .unwrap();

        // Off writes nothing
        assert!(
            persist_mediainfo_sidecar(MediaInfoPersistMode::Off, &data_dir, &mkv_path, &sample)
                .await
                .unwrap()
                .is_none()
        );

        // Central mirror persists & loads for local file
        let central_written =
            persist_mediainfo_sidecar(MediaInfoPersistMode::Central, &data_dir, &mkv_path, &sample)
                .await
                .unwrap()
                .expect("central mode should write file");
        assert!(central_written.starts_with(data_dir.join("mediainfo")));

        let loaded_central =
            probe_mediainfo_sidecar(&mkv_path, mkv_path.to_str().unwrap(), Some(&data_dir))
                .await
                .expect("should load central mirror");
        assert_eq!(loaded_central.run_time_ticks, Some(60_000_000_000));

        // Changing local video file size invalidates stale sidecar
        std::fs::write(&mkv_path, vec![1u8; 8192]).unwrap();
        assert!(
            probe_mediainfo_sidecar(&mkv_path, mkv_path.to_str().unwrap(), Some(&data_dir))
                .await
                .is_none(),
            "stale local mediainfo sidecar must be ignored when file size changes"
        );

        // Alongside mode writes sibling StrmAssistant JSON for .strm without invalidating on .strm file size
        // AND must never leak tokenized/credentialed remote STRM URLs onto disk.
        let remote_sample = parse_mediainfo_sidecar(
            br#"{"MediaSources":[{"Container":"mkv","Size":5000000000,"Bitrate":20000000,"RunTimeTicks":72000000000,"MediaStreams":[{"Index":0,"Type":"Video","Codec":"hevc","Width":3840,"Height":2160}]}]}"#,
            "https://user:supersecret@cdn.example.invalid/remote.mkv?token=signed-secret",
        )
        .unwrap();
        let sibling_written = persist_mediainfo_sidecar(
            MediaInfoPersistMode::Alongside,
            &data_dir,
            &strm_path,
            &remote_sample,
        )
        .await
        .unwrap()
        .expect("alongside mode should write sibling file");
        assert_eq!(
            sibling_written,
            media_dir.join("Remote (2025)-mediainfo.json")
        );
        let raw_on_disk = std::fs::read_to_string(&sibling_written).unwrap();
        assert!(
            !raw_on_disk.contains("supersecret") && !raw_on_disk.contains("signed-secret"),
            "persisted mediainfo sidecar must never write remote STRM credentials or tokens to disk"
        );

        let loaded_strm = probe_mediainfo_sidecar(
            &strm_path,
            "https://cdn.example.invalid/remote.mkv?token=rotated",
            Some(&data_dir),
        )
        .await
        .expect("strm sibling sidecar should load even with rotated token");
        assert_eq!(loaded_strm.source_info.size, Some(5_000_000_000));
        assert_eq!(loaded_strm.source_info.media_streams[0].width, Some(3840));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ffprobe_sidecar_derives_hdr_sdr_video_range_and_remote_probe_without_size_is_complete() {
        let hdr_json = br#"{
            "format": { "format_name": "matroska,webm", "duration": "120.0" },
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "color_range": "tv",
                    "color_transfer": "smpte2084",
                    "color_primaries": "bt2020",
                    "color_space": "bt2020nc"
                },
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "channels": 2
                }
            ]
        }"#;
        let parsed = parse_mediainfo_sidecar(hdr_json, "https://cdn.example.invalid/movie.mkv")
            .expect("should parse HDR ffprobe JSON");
        let video = &parsed.source_info.media_streams[0];
        assert_eq!(
            video.video_range.as_deref(),
            Some("HDR"),
            "smpte2084 must produce VideoRange = HDR, not color_range tv/pc"
        );
        assert_eq!(
            video.extended_video_type,
            Some(emby_dto::enums::ExtendedVideoTypes::Hdr10)
        );
        assert!(
            parsed.is_complete_for_playback(),
            "Remote probe result with valid AV streams must not be rejected just because HEAD/size/bitrate is absent"
        );
    }

    #[tokio::test]
    async fn probe_interrupt_callback_aborts_stalled_remote_and_expired_local_probes() {
        // 1. Remote stalled HTTP endpoint: accepts TCP connection, never sends bytes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stall_server = tokio::spawn(async move {
            if let Ok((_socket, _)) = listener.accept().await {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
        let started = std::time::Instant::now();
        let url = format!("http://{addr}/stalled.mkv");
        let err = tokio::task::spawn_blocking(move || {
            probe_sync_with_timeout(&url, true, std::time::Duration::from_millis(200))
        })
        .await
        .unwrap()
        .unwrap_err();
        stall_server.abort();
        assert!(
            is_probe_timeout_error(&err),
            "expected probe timeout error, got: {err}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "interrupt callback should abort promptly, elapsed: {:?}",
            started.elapsed()
        );

        // 2. Local file with zero deadline hits `input_with_interrupt` immediately.
        let temp_file = std::env::temp_dir().join(format!(
            "linlang-probe-timeout-{}.bin",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&temp_file, vec![0_u8; 64 * 1024]).unwrap();
        let path_str = temp_file.to_string_lossy().into_owned();
        let local_err = tokio::task::spawn_blocking(move || {
            probe_sync_with_timeout(&path_str, false, std::time::Duration::ZERO)
        })
        .await
        .unwrap()
        .unwrap_err();
        let _ = std::fs::remove_file(&temp_file);
        assert!(
            is_probe_timeout_error(&local_err),
            "expected local probe timeout error, got: {local_err}"
        );
    }

    #[tokio::test]
    async fn scan_probe_respects_background_cpu_budget_while_playback_bypasses_it() {
        let missing = std::env::temp_dir().join(format!(
            "linlang-cpu-budget-probe-{}.mkv",
            uuid::Uuid::new_v4()
        ));
        let data_dir = std::env::temp_dir();
        let source = MediaSource::local(missing.as_path());
        let probe_semaphore = Arc::new(Semaphore::new(2));
        let cpu_budget = Arc::new(Semaphore::new(1));

        let held_permit = Arc::clone(&cpu_budget).acquire_owned().await.unwrap();

        let playback_res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resolve_media_probe(MediaProbeRequest {
                intent: ProbeIntent::Playback,
                source: &source,
                media_path: Some(missing.as_path()),
                data_dir: data_dir.as_path(),
                prefer_sidecar: false,
                persist_mode: emby_core::state::MediaInfoPersistMode::Off,
                allow_live_probe: true,
                allow_remote_strm_probe: false,
                remote_strm_interval_ms: 0,
                probe_semaphore: &probe_semaphore,
                background_cpu_budget: Some(&cpu_budget),
                background_probe_gate: None,
                remote_strm_throttle: None,
                known_sibling_sidecar: None,
                check_central_sidecar: false,
                known_local_file_size: None,
            }),
        )
        .await
        .expect("playback probe must bypass exhausted background_cpu_budget");
        assert!(playback_res.is_err());
        assert_eq!(cpu_budget.available_permits(), 0);

        let scan_fut = resolve_media_probe(MediaProbeRequest {
            intent: ProbeIntent::Scan,
            source: &source,
            media_path: Some(missing.as_path()),
            data_dir: data_dir.as_path(),
            prefer_sidecar: false,
            persist_mode: emby_core::state::MediaInfoPersistMode::Off,
            allow_live_probe: true,
            allow_remote_strm_probe: false,
            remote_strm_interval_ms: 0,
            probe_semaphore: &probe_semaphore,
            background_cpu_budget: Some(&cpu_budget),
            background_probe_gate: None,
            remote_strm_throttle: None,
            known_sibling_sidecar: None,
            check_central_sidecar: false,
            known_local_file_size: None,
        });
        tokio::pin!(scan_fut);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut scan_fut)
                .await
                .is_err(),
            "scan probe should wait while background_cpu_budget is exhausted"
        );

        drop(held_permit);
        let scan_res = tokio::time::timeout(std::time::Duration::from_secs(5), scan_fut)
            .await
            .expect("scan probe should resume after background_cpu_budget permit is released");
        assert!(scan_res.is_err());
        assert_eq!(cpu_budget.available_permits(), 1);
    }

    #[tokio::test]
    async fn blocked_scan_probes_do_not_starve_foreground_playback_probe_semaphore() {
        let missing = std::env::temp_dir().join(format!(
            "linlang-probe-starvation-{}.mkv",
            uuid::Uuid::new_v4()
        ));
        let data_dir = std::env::temp_dir();
        let source = MediaSource::local(missing.as_path());
        // Simulate a 2-core NAS: 2 probe slots, 1 background CPU slot currently held
        // by another background job (e.g. preview extraction).
        let probe_semaphore = Arc::new(Semaphore::new(2));
        let cpu_budget = Arc::new(Semaphore::new(1));
        let held_cpu = Arc::clone(&cpu_budget).acquire_owned().await.unwrap();

        let make_scan = |probe_sem: Arc<Semaphore>, budget: Arc<Semaphore>| {
            let path = missing.clone();
            let dir = data_dir.clone();
            tokio::spawn(async move {
                let src = MediaSource::local(path.as_path());
                resolve_media_probe(MediaProbeRequest {
                    intent: ProbeIntent::Scan,
                    source: &src,
                    media_path: Some(path.as_path()),
                    data_dir: dir.as_path(),
                    prefer_sidecar: false,
                    persist_mode: emby_core::state::MediaInfoPersistMode::Off,
                    allow_live_probe: true,
                    allow_remote_strm_probe: false,
                    remote_strm_interval_ms: 0,
                    probe_semaphore: &probe_sem,
                    background_cpu_budget: Some(&budget),
                    background_probe_gate: None,
                    remote_strm_throttle: None,
                    known_sibling_sidecar: None,
                    check_central_sidecar: false,
                    known_local_file_size: None,
                })
                .await
            })
        };

        let scan1 = make_scan(Arc::clone(&probe_semaphore), Arc::clone(&cpu_budget));
        let scan2 = make_scan(Arc::clone(&probe_semaphore), Arc::clone(&cpu_budget));
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        // Even with 2 Scan probes queued behind `cpu_budget`, neither should hold
        // a `probe_semaphore` permit, so foreground `Playback` proceeds immediately.
        assert_eq!(probe_semaphore.available_permits(), 2);
        let playback_res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resolve_media_probe(MediaProbeRequest {
                intent: ProbeIntent::Playback,
                source: &source,
                media_path: Some(missing.as_path()),
                data_dir: data_dir.as_path(),
                prefer_sidecar: false,
                persist_mode: emby_core::state::MediaInfoPersistMode::Off,
                allow_live_probe: true,
                allow_remote_strm_probe: false,
                remote_strm_interval_ms: 0,
                probe_semaphore: &probe_semaphore,
                background_cpu_budget: Some(&cpu_budget),
                background_probe_gate: None,
                remote_strm_throttle: None,
                known_sibling_sidecar: None,
                check_central_sidecar: false,
                known_local_file_size: None,
            }),
        )
        .await
        .expect("queued scan probes must not starve foreground PlaybackInfo probes");
        assert!(playback_res.is_err());

        drop(held_cpu);
        let _ = scan1.await;
        let _ = scan2.await;
    }

    #[test]
    fn extracts_video_stream_params_directly_from_codecpar() {
        use ffmpeg_sys_next as ffi;

        // 1. 8-bit SDR H.264 High @ L4.1
        let mut h264 = OwnedCodecParameters::new();
        unsafe {
            let p = h264.as_mut_ptr();
            (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
            (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_H264;
            (*p).width = 1920;
            (*p).height = 1080;
            (*p).profile = AV_PROFILE_H264_HIGH;
            (*p).level = 41;
            (*p).format = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as std::ffi::c_int;
            (*p).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            (*p).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
            (*p).color_space = ffi::AVColorSpace::AVCOL_SPC_BT709;
            (*p).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
        }
        let mut ms = MediaStream::default();
        unsafe { populate_video_stream_params(&mut ms, h264.as_ptr()) };
        assert_eq!(ms.width, Some(1920));
        assert_eq!(ms.height, Some(1080));
        assert_eq!(ms.profile.as_deref(), Some("High"));
        assert_eq!(ms.level, Some(41.0));
        assert_eq!(ms.bit_depth, Some(8));
        assert_eq!(ms.color_transfer.as_deref(), Some("bt709"));
        assert_eq!(ms.color_primaries.as_deref(), Some("bt709"));
        assert_eq!(ms.color_space.as_deref(), Some("bt709"));
        assert_eq!(ms.color_range.as_deref(), Some("tv"));

        // 2. 10-bit HDR10 HEVC Main 10 @ L5.1
        let mut hevc = OwnedCodecParameters::new();
        unsafe {
            let p = hevc.as_mut_ptr();
            (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
            (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_HEVC;
            (*p).width = 3840;
            (*p).height = 2160;
            (*p).profile = AV_PROFILE_HEVC_MAIN_10;
            (*p).level = 153;
            (*p).format = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as std::ffi::c_int;
            (*p).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
            (*p).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT2020;
            (*p).color_space = ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL;
            (*p).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
        }
        let mut hdr_ms = MediaStream::default();
        unsafe { populate_video_stream_params(&mut hdr_ms, hevc.as_ptr()) };
        apply_video_range_classification(&mut hdr_ms, None);
        assert_eq!(hdr_ms.width, Some(3840));
        assert_eq!(hdr_ms.height, Some(2160));
        assert_eq!(hdr_ms.profile.as_deref(), Some("Main 10"));
        assert_eq!(hdr_ms.level, Some(153.0));
        assert_eq!(hdr_ms.bit_depth, Some(10));
        assert_eq!(hdr_ms.color_transfer.as_deref(), Some("smpte2084"));
        assert_eq!(hdr_ms.color_primaries.as_deref(), Some("bt2020"));
        assert_eq!(hdr_ms.color_space.as_deref(), Some("bt2020nc"));
        assert_eq!(hdr_ms.color_range.as_deref(), Some("tv"));
        assert_eq!(hdr_ms.video_range.as_deref(), Some("HDR"));
        assert_eq!(hdr_ms.video_range_type.as_deref(), Some("HDR10"));
        assert_eq!(
            hdr_ms.extended_video_type,
            Some(emby_dto::enums::ExtendedVideoTypes::Hdr10)
        );

        // 3. Unspecified dimensions/colors, unknown pixel format, and bits_per_raw_sample fallback
        let mut unknown = OwnedCodecParameters::new();
        unsafe {
            let p = unknown.as_mut_ptr();
            (*p).width = 0;
            (*p).height = -1;
            (*p).level = -99;
            (*p).format = 999_999;
            (*p).bits_per_raw_sample = 12;
            (*p).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED;
            (*p).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED;
            (*p).color_space = ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED;
            (*p).color_range = ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED;
        }
        let mut unknown_ms = MediaStream::default();
        unsafe { populate_video_stream_params(&mut unknown_ms, unknown.as_ptr()) };
        assert_eq!(unknown_ms.width, None);
        assert_eq!(unknown_ms.height, None);
        assert_eq!(unknown_ms.level, None);
        assert_eq!(unknown_ms.bit_depth, Some(12));
        assert_eq!(unknown_ms.color_transfer, None);
        assert_eq!(unknown_ms.color_primaries, None);
        assert_eq!(unknown_ms.color_space, None);
        assert_eq!(unknown_ms.color_range, None);
        assert_eq!(pixel_format_bit_depth(-1), None);
        assert_eq!(pixel_format_bit_depth(999_999), None);
    }

    #[test]
    fn safely_handles_corrupt_vui_discriminants_and_dovi_side_data() {
        use ffmpeg_sys_next as ffi;

        // Corrupt container VUI bytes exceeding Rust enum discriminants
        let mut corrupt_vui = OwnedCodecParameters::new();
        unsafe {
            let p = corrupt_vui.as_mut_ptr();
            std::ptr::addr_of_mut!((*p).codec_id)
                .cast::<std::ffi::c_int>()
                .write(999_999);
            std::ptr::addr_of_mut!((*p).color_trc)
                .cast::<std::ffi::c_int>()
                .write(250);
            std::ptr::addr_of_mut!((*p).color_primaries)
                .cast::<std::ffi::c_int>()
                .write(251);
            std::ptr::addr_of_mut!((*p).color_space)
                .cast::<std::ffi::c_int>()
                .write(252);
            std::ptr::addr_of_mut!((*p).color_range)
                .cast::<std::ffi::c_int>()
                .write(-7);
        }
        let mut corrupt_ms = MediaStream::default();
        unsafe { populate_video_stream_params(&mut corrupt_ms, corrupt_vui.as_ptr()) };
        assert_eq!(corrupt_ms.profile, None);
        assert_eq!(corrupt_ms.color_transfer, None);
        assert_eq!(corrupt_ms.color_primaries, None);
        assert_eq!(corrupt_ms.color_space, None);
        assert_eq!(corrupt_ms.color_range, None);
        assert_eq!(codec_name_for_raw_id(999_999), None);
        assert_eq!(codec_name_for_raw_id(-1), None);

        // 4. Dolby Vision configuration record side data on AVCodecParameters
        let mut dovi_record = [1_u8, 0, 8, 6];
        let mut side_data_entry = ffi::AVPacketSideData {
            data: dovi_record.as_mut_ptr(),
            size: dovi_record.len(),
            type_: ffi::AVPacketSideDataType::AV_PKT_DATA_DOVI_CONF,
        };
        let mut dovi_params = OwnedCodecParameters::new();
        unsafe {
            let p = dovi_params.as_mut_ptr();
            (*p).coded_side_data = &mut side_data_entry;
            (*p).nb_coded_side_data = 1;
            let detected = detect_dovi_profile_from_codecpar(p);
            (*p).coded_side_data = std::ptr::null_mut();
            (*p).nb_coded_side_data = 0;
            assert_eq!(detected, Some(8));
        }
    }

    #[test]
    fn extracts_audio_stream_params_directly_from_codecpar() {
        use ffmpeg_sys_next as ffi;

        // 1. AAC LC stereo 48 kHz
        let mut aac = OwnedCodecParameters::new();
        unsafe {
            let p = aac.as_mut_ptr();
            (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_AUDIO;
            (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_AAC;
            (*p).profile = AV_PROFILE_AAC_LOW;
            (*p).ch_layout.nb_channels = 2;
            (*p).sample_rate = 48_000;
            (*p).bits_per_raw_sample = 0;
        }
        let mut aac_ms = MediaStream::default();
        unsafe { populate_audio_stream_params(&mut aac_ms, aac.as_ptr()) };
        assert_eq!(aac_ms.channels, Some(2));
        assert_eq!(aac_ms.sample_rate, Some(48_000));
        assert_eq!(aac_ms.channel_layout.as_deref(), Some("stereo"));
        assert_eq!(aac_ms.profile.as_deref(), Some("LC"));
        assert_eq!(aac_ms.bit_depth, None);

        // 2. DTS-HD MA 5.1 preserves profile-derived 24-bit depth
        let mut dts = OwnedCodecParameters::new();
        unsafe {
            let p = dts.as_mut_ptr();
            (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_AUDIO;
            (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_DTS;
            (*p).profile = AV_PROFILE_DTS_HD_MA;
            (*p).ch_layout.nb_channels = 6;
            (*p).sample_rate = 48_000;
            (*p).bits_per_raw_sample = 0;
        }
        let mut dts_ms = MediaStream::default();
        unsafe { populate_audio_stream_params(&mut dts_ms, dts.as_ptr()) };
        assert_eq!(dts_ms.channels, Some(6));
        assert_eq!(dts_ms.sample_rate, Some(48_000));
        assert_eq!(dts_ms.channel_layout.as_deref(), Some("5.1"));
        assert_eq!(dts_ms.profile.as_deref(), Some("DTS-HD MA"));
        assert_eq!(dts_ms.bit_depth, Some(24));

        // 3. Lossless FLAC 7.1 96 kHz 24-bit uses bits_per_raw_sample fallback
        let mut flac = OwnedCodecParameters::new();
        unsafe {
            let p = flac.as_mut_ptr();
            (*p).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_AUDIO;
            (*p).codec_id = ffi::AVCodecID::AV_CODEC_ID_FLAC;
            (*p).ch_layout.nb_channels = 8;
            (*p).sample_rate = 96_000;
            (*p).bits_per_raw_sample = 24;
        }
        let mut flac_ms = MediaStream::default();
        unsafe { populate_audio_stream_params(&mut flac_ms, flac.as_ptr()) };
        assert_eq!(flac_ms.channels, Some(8));
        assert_eq!(flac_ms.sample_rate, Some(96_000));
        assert_eq!(flac_ms.channel_layout.as_deref(), Some("7.1"));
        assert_eq!(flac_ms.profile, None);
        assert_eq!(flac_ms.bit_depth, Some(24));

        // 4. Zero/unknown channel count and sample rate yield None
        let empty = OwnedCodecParameters::new();
        let mut empty_ms = MediaStream::default();
        unsafe { populate_audio_stream_params(&mut empty_ms, empty.as_ptr()) };
        assert_eq!(empty_ms.channels, None);
        assert_eq!(empty_ms.sample_rate, None);
        assert_eq!(empty_ms.channel_layout, None);
        assert_eq!(empty_ms.profile, None);
        assert_eq!(empty_ms.bit_depth, None);
    }

    fn ffmpeg_is_available() -> bool {
        matches!(
            std::process::Command::new("ffmpeg").arg("-version").output(),
            Ok(out) if out.status.success()
        )
    }

    #[test]
    fn probe_sync_extracts_h264_and_aac_metadata_from_real_mp4() {
        if !ffmpeg_is_available() {
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "linlang-probe-codecpar-mp4-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let mp4_path = dir.join("sdr_clip.mp4");
        let mp4_status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x240:r=24:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-vf",
                "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv",
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-level:v",
                "3.1",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-shortest",
            ])
            .arg(&mp4_path)
            .output()
            .expect("ffmpeg should run");
        assert!(
            mp4_status.status.success(),
            "ffmpeg mp4 generation failed: {}",
            String::from_utf8_lossy(&mp4_status.stderr)
        );

        let mp4_probe = probe_sync(&mp4_path.to_string_lossy(), false)
            .expect("probe_sync should succeed on generated mp4");
        assert!(mp4_probe.is_complete_for_playback());
        assert!(mp4_probe.run_time_ticks.unwrap_or(0) > 0);
        assert!(mp4_probe.source_info.size.unwrap_or(0) > 0);

        let video = mp4_probe
            .source_info
            .media_streams
            .iter()
            .find(|s| s.stream_type == Some(MediaStreamType::Video))
            .expect("mp4 should have video stream");
        assert_eq!(video.codec.as_deref(), Some("h264"));
        assert_eq!(video.width, Some(320));
        assert_eq!(video.height, Some(240));
        assert_eq!(video.profile.as_deref(), Some("High"));
        assert_eq!(video.level, Some(31.0));
        assert_eq!(video.bit_depth, Some(8));
        assert_eq!(video.color_transfer.as_deref(), Some("bt709"));
        assert_eq!(video.color_primaries.as_deref(), Some("bt709"));
        assert_eq!(video.color_space.as_deref(), Some("bt709"));
        assert_eq!(video.color_range.as_deref(), Some("tv"));
        assert_eq!(video.video_range.as_deref(), Some("SDR"));
        assert!(
            video
                .average_frame_rate
                .is_some_and(|fps| (fps - 24.0).abs() < 0.5),
            "expected ~24fps, got {:?}",
            video.average_frame_rate
        );

        let audio = mp4_probe
            .source_info
            .media_streams
            .iter()
            .find(|s| s.stream_type == Some(MediaStreamType::Audio))
            .expect("mp4 should have audio stream");
        assert_eq!(audio.codec.as_deref(), Some("aac"));
        assert_eq!(audio.channels, Some(2));
        assert_eq!(audio.sample_rate, Some(48_000));
        assert_eq!(audio.channel_layout.as_deref(), Some("stereo"));
        assert_eq!(audio.profile.as_deref(), Some("LC"));
        assert_eq!(audio.bit_depth, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_sync_extracts_hevc_hdr10_and_flac_metadata_from_real_mkv() {
        if !ffmpeg_is_available() {
            return;
        }

        let dir = std::env::temp_dir().join(format!(
            "linlang-probe-codecpar-mkv-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let mkv_path = dir.join("hdr10_clip.mkv");
        let mkv_status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=320x240:r=25:d=0.5",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=5.1:sample_rate=48000",
                "-t",
                "0.5",
                "-vf",
                "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
                "-c:v",
                "libx265",
                "-x265-params",
                "log-level=error",
                "-pix_fmt",
                "yuv420p10le",
                "-c:a",
                "flac",
                "-sample_fmt",
                "s32",
                "-bits_per_raw_sample",
                "24",
            ])
            .arg(&mkv_path)
            .output()
            .expect("ffmpeg should run");
        if !mkv_status.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mkv_probe = probe_sync(&mkv_path.to_string_lossy(), false)
            .expect("probe_sync should succeed on generated HDR10 mkv");
        assert_eq!(mkv_probe.source_info.container.as_deref(), Some("matroska"));

        let hdr_video = mkv_probe
            .source_info
            .media_streams
            .iter()
            .find(|s| s.stream_type == Some(MediaStreamType::Video))
            .expect("mkv should have video stream");
        assert_eq!(hdr_video.codec.as_deref(), Some("hevc"));
        assert_eq!(hdr_video.width, Some(320));
        assert_eq!(hdr_video.height, Some(240));
        assert_eq!(hdr_video.profile.as_deref(), Some("Main 10"));
        assert_eq!(hdr_video.bit_depth, Some(10));
        assert_eq!(hdr_video.color_transfer.as_deref(), Some("smpte2084"));
        assert_eq!(hdr_video.color_primaries.as_deref(), Some("bt2020"));
        assert_eq!(hdr_video.color_space.as_deref(), Some("bt2020nc"));
        assert_eq!(hdr_video.color_range.as_deref(), Some("tv"));
        assert_eq!(hdr_video.video_range.as_deref(), Some("HDR"));
        assert_eq!(hdr_video.video_range_type.as_deref(), Some("HDR10"));
        assert_eq!(
            hdr_video.extended_video_type,
            Some(emby_dto::enums::ExtendedVideoTypes::Hdr10)
        );

        let flac_audio = mkv_probe
            .source_info
            .media_streams
            .iter()
            .find(|s| s.stream_type == Some(MediaStreamType::Audio))
            .expect("mkv should have audio stream");
        assert_eq!(flac_audio.codec.as_deref(), Some("flac"));
        assert_eq!(flac_audio.channels, Some(6));
        assert_eq!(flac_audio.sample_rate, Some(48_000));
        assert_eq!(flac_audio.channel_layout.as_deref(), Some("5.1"));
        assert_eq!(flac_audio.bit_depth, Some(24));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
