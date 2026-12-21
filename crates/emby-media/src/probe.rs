//! Media probe engine — extracts technical metadata from media files using ffmpeg-next.
//!
//! All FFI calls are wrapped in `tokio::task::spawn_blocking` to avoid blocking
//! the async runtime. Concurrent probes are limited by a Semaphore.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use emby_core::error::{AppError, AppResult};
use emby_dto::enums::{MediaProtocol, MediaSourceType, MediaStreamType, SubtitleDeliveryMethod};
use emby_dto::media_source::{MediaSourceInfo, MediaStream};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::strm::MediaSource;
use crate::strm::redact_media_url;

const REMOTE_IO_TIMEOUT_MICROS: &str = "30000000";
const MAX_MEDIAINFO_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;

/// Extracted media information from a probe operation.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub source_info: MediaSourceInfo,
    /// Duration in ticks (100-nanosecond units, same as Emby's RunTimeTicks)
    pub run_time_ticks: Option<i64>,
    /// Detected Dolby Vision profile (if any)
    pub dovi_profile: Option<u8>,
}

/// Media probe engine with concurrency limiting.
pub struct MediaProbeEngine {
    semaphore: Arc<Semaphore>,
}

impl MediaProbeEngine {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    /// Reuse a process-wide probe budget when several callers can issue
    /// probes concurrently (library scans, metadata refreshes, and playback
    /// preparation).  Creating a separate engine per workflow would make
    /// each workflow's limit independent and allow their combined FFmpeg FFI
    /// work to exceed the configured capacity.
    pub fn with_semaphore(semaphore: Arc<Semaphore>) -> Self {
        Self { semaphore }
    }

    /// Probe a media source and return its technical metadata.
    /// FFI calls run in a blocking thread pool via spawn_blocking.
    pub async fn probe(&self, source: &MediaSource) -> AppResult<ProbeResult> {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| AppError::InternalError("Probe semaphore closed".into()))?;

        let input = source.as_ffmpeg_input();
        let is_remote = source.is_remote();
        let mut result = tokio::task::spawn_blocking({
            let input = input.clone();
            move || probe_sync(&input, is_remote)
        })
        .await
        .map_err(|e| AppError::InternalError(format!("Probe task panicked: {e}")))??;

        if is_remote && result.source_info.size.is_none() {
            result.source_info.size = remote_content_length(&input).await;
        }
        Ok(result)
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

fn is_text_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "srt" | "subrip" | "ass" | "ssa" | "vtt" | "webvtt" | "ttml" | "mov_text"
    )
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

fn audio_profile_name(profile: ffmpeg_next::codec::profile::Profile) -> Option<&'static str> {
    use ffmpeg_next::codec::profile::{AAC, DTS, Profile};

    match profile {
        Profile::AAC(AAC::Main) => Some("Main"),
        Profile::AAC(AAC::Low) => Some("LC"),
        Profile::AAC(AAC::SSR) => Some("SSR"),
        Profile::AAC(AAC::LTP) => Some("LTP"),
        Profile::AAC(AAC::HE) => Some("HE-AAC"),
        Profile::AAC(AAC::HEv2) => Some("HE-AACv2"),
        Profile::AAC(AAC::LD) => Some("LD"),
        Profile::AAC(AAC::ELD) => Some("ELD"),
        Profile::AAC(AAC::MPEG2Low) => Some("MPEG-2 LC"),
        Profile::AAC(AAC::MPEG2HE) => Some("MPEG-2 HE-AAC"),
        Profile::DTS(DTS::HD_MA) => Some("DTS-HD MA"),
        Profile::DTS(DTS::HD_HRA) => Some("DTS-HD HRA"),
        Profile::DTS(DTS::ES) => Some("DTS-ES"),
        Profile::DTS(DTS::_96_24) => Some("DTS 96/24"),
        Profile::DTS(DTS::Express) => Some("DTS Express"),
        Profile::DTS(DTS::Default) => Some("DTS"),
        _ => None,
    }
}

fn audio_bit_depth(profile: ffmpeg_next::codec::profile::Profile) -> Option<i32> {
    use ffmpeg_next::codec::profile::{DTS, Profile};

    match profile {
        Profile::DTS(DTS::HD_MA) => Some(24),
        _ => None,
    }
}

fn video_profile_name(profile: ffmpeg_next::codec::profile::Profile) -> Option<&'static str> {
    use ffmpeg_next::codec::profile::{H264, HEVC, Profile};

    match profile {
        Profile::H264(H264::Baseline) => Some("Baseline"),
        Profile::H264(H264::ConstrainedBaseline) => Some("Constrained Baseline"),
        Profile::H264(H264::Main) => Some("Main"),
        Profile::H264(H264::High) => Some("High"),
        Profile::H264(H264::High10) => Some("High 10"),
        Profile::H264(H264::High422) => Some("High 4:2:2"),
        Profile::H264(H264::High444) | Profile::H264(H264::High444Predictive) => {
            Some("High 4:4:4 Predictive")
        }
        Profile::HEVC(HEVC::Main) => Some("Main"),
        Profile::HEVC(HEVC::Main10) => Some("Main 10"),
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

/// Synchronous probe implementation — runs in a blocking thread.
fn probe_sync(input: &str, force_direct_http: bool) -> AppResult<ProbeResult> {
    use ffmpeg_next as ffmpeg;

    let error_path = if force_direct_http {
        redact_media_url(input)
    } else {
        input.to_string()
    };

    // Initialize ffmpeg (idempotent)
    ffmpeg::init().map_err(|e| AppError::MediaProbeError {
        path: error_path.clone(),
        reason: format!("ffmpeg init failed: {e}"),
    })?;

    let context = if force_direct_http {
        let mut options = ffmpeg::Dictionary::new();
        options.set("http_proxy", "");
        // libavformat otherwise permits an infinite network read timeout.
        // A dead STRM origin would permanently occupy both a blocking thread
        // and one of the process-wide probe permits.
        options.set("rw_timeout", REMOTE_IO_TIMEOUT_MICROS);
        options.set("timeout", REMOTE_IO_TIMEOUT_MICROS);
        ffmpeg::format::input_with_dictionary(&input, options)
    } else {
        ffmpeg::format::input(&input)
    }
    .map_err(|e| AppError::MediaProbeError {
        path: error_path,
        reason: format!("Cannot open media: {e}"),
    })?;

    let mut streams: Vec<MediaStream> = Vec::new();
    let mut dovi_profile: Option<u8> = None;

    for (stream_idx, stream) in context.streams().enumerate() {
        let medium = stream.parameters().medium();
        let disposition = stream.disposition();

        let stream_type = match medium {
            ffmpeg::media::Type::Video => MediaStreamType::Video,
            ffmpeg::media::Type::Audio => MediaStreamType::Audio,
            ffmpeg::media::Type::Subtitle => MediaStreamType::Subtitle,
            ffmpeg::media::Type::Attachment => MediaStreamType::Attachment,
            ffmpeg::media::Type::Data => MediaStreamType::Data,
            _ => MediaStreamType::Unknown,
        };

        if disposition.contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC)
            || matches!(
                stream_type,
                MediaStreamType::Attachment | MediaStreamType::Data | MediaStreamType::Unknown
            )
        {
            continue;
        }

        // Codec name from codec ID
        let codec_name = ffmpeg::codec::decoder::find(stream.parameters().id())
            .map(|c| normalize_codec_name(c.name()).to_string());

        let mut ms = MediaStream {
            index: stream_idx as i32,
            stream_type: Some(stream_type.clone()),
            codec: codec_name,
            // Disposition flags
            is_default: disposition.contains(ffmpeg::format::stream::Disposition::DEFAULT),
            is_forced: disposition.contains(ffmpeg::format::stream::Disposition::FORCED),
            ..Default::default()
        };

        match stream_type {
            MediaStreamType::Video => {
                // Decode video parameters
                if let Ok(ctx) =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                    && let Ok(video) = ctx.decoder().video()
                {
                    ms.width = i32::try_from(video.width()).ok();
                    ms.height = i32::try_from(video.height()).ok();
                    ms.profile = video_profile_name(video.profile()).map(str::to_string);
                    ms.level = codec_level(unsafe { (*video.as_ptr()).level });
                    ms.bit_depth = video
                        .format()
                        .descriptor()
                        .and_then(|descriptor| pixel_bit_depth(descriptor.name()));
                    ms.color_transfer = video
                        .color_transfer_characteristic()
                        .name()
                        .map(str::to_string);
                    ms.color_primaries = video.color_primaries().name().map(str::to_string);
                    ms.color_space = video.color_space().name().map(str::to_string);
                    ms.video_range = video.color_range().name().map(str::to_string);
                }

                // Frame rate
                let rate = stream.avg_frame_rate();
                if rate.1 != 0 {
                    ms.average_frame_rate = Some(rate.0 as f32 / rate.1 as f32);
                }
                let rate = stream.rate();
                if rate.1 != 0 {
                    ms.real_frame_rate = Some(rate.0 as f32 / rate.1 as f32);
                }

                // Check metadata for Dolby Vision info
                if let Some(dv) = stream.metadata().get("dv_profile")
                    && let Ok(p) = dv.parse::<u8>()
                {
                    dovi_profile = Some(p);
                    ms.video_range_type = Some(format!("DoviProfile{p}"));
                }
            }
            MediaStreamType::Audio => {
                if let Ok(ctx) =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                    && let Ok(audio) = ctx.decoder().audio()
                {
                    ms.channels = Some(i32::from(audio.channels()));
                    ms.sample_rate = i32::try_from(audio.rate()).ok();
                    ms.channel_layout = channel_layout_label(ms.channels);
                    let profile = audio.profile();
                    ms.profile = audio_profile_name(profile).map(str::to_string);
                    ms.bit_depth = audio_bit_depth(profile);
                }
            }
            MediaStreamType::Subtitle => {
                ms.delivery_method = Some(SubtitleDeliveryMethod::Embed);
                let is_text = ms.codec.as_deref().is_some_and(is_text_subtitle_codec);
                ms.is_text_subtitle_stream = is_text;
                ms.supports_external_stream = is_text;
            }
            MediaStreamType::Attachment => {
                ms.title = stream.metadata().get("filename").map(String::from);
                ms.display_title = ms.title.clone();
            }
            _ => {}
        }

        // Metadata tags
        if let Some(lang) = stream.metadata().get("language") {
            ms.language = Some(lang.to_string());
        }
        if let Some(title) = stream.metadata().get("title") {
            ms.title = Some(title.to_string());
        }

        streams.push(ms);
    }

    // Duration: ffmpeg AV_TIME_BASE = 1,000,000 (microseconds)
    // Emby ticks = 100 nanoseconds → multiply by 10
    let duration_us = context.duration();
    let run_time_ticks = (duration_us > 0)
        .then(|| duration_us.checked_mul(10))
        .flatten();

    let bitrate = if context.bit_rate() > 0 {
        i32::try_from(context.bit_rate()).ok()
    } else {
        None
    };

    let container = context
        .format()
        .name()
        .split(',')
        .next()
        .unwrap_or("")
        .to_string();

    let size = std::fs::metadata(input)
        .ok()
        .and_then(|metadata| i64::try_from(metadata.len()).ok());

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

/// Return candidate sibling `-mediainfo.json` sidecar paths for a `.strm` file.
pub fn strm_mediainfo_sidecar_candidates(strm_path: &Path) -> Vec<PathBuf> {
    let is_strm = strm_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
    if !is_strm {
        return Vec::new();
    }
    let Some(parent) = strm_path.parent() else {
        return Vec::new();
    };
    let mut candidates = Vec::with_capacity(3);
    if let Some(stem) = strm_path.file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        candidates.push(parent.join(format!("{stem}-mediainfo.json")));
        candidates.push(parent.join(format!("{stem}.mediainfo.json")));
    }
    if let Some(file_name) = strm_path.file_name().and_then(|s| s.to_str())
        && !file_name.is_empty()
    {
        candidates.push(parent.join(format!("{file_name}-mediainfo.json")));
    }
    candidates
}

/// Attempt to load pre-computed technical media info from a sibling
/// `-mediainfo.json` sidecar next to a `.strm` file without opening or probing
/// the remote video target.
///
/// Supports both Emby `MediaSources` / `MediaSourceInfo` JSON (e.g. Symedia /
/// Emby metadata extractors) and raw `ffprobe -show_format -show_streams` JSON.
/// Returns `Ok(None)` when no valid sidecar exists; corrupt sidecars log a
/// warning and fall back cleanly to normal probing.
pub async fn probe_strm_mediainfo_sidecar(
    strm_path: &Path,
    resolved_target: &str,
) -> Option<ProbeResult> {
    for candidate in strm_mediainfo_sidecar_candidates(strm_path) {
        let meta = match tokio::fs::metadata(&candidate).await {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    path = %candidate.display(),
                    %error,
                    "Failed to inspect STRM mediainfo sidecar"
                );
                continue;
            }
        };
        if meta.len() == 0 || meta.len() > MAX_MEDIAINFO_SIDECAR_BYTES {
            tracing::warn!(
                path = %candidate.display(),
                bytes = meta.len(),
                "Ignoring STRM mediainfo sidecar with unexpected file size"
            );
            continue;
        }
        let raw = match tokio::fs::read(&candidate).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(
                    path = %candidate.display(),
                    %error,
                    "Failed to read STRM mediainfo sidecar"
                );
                continue;
            }
        };
        match parse_mediainfo_sidecar(&raw, resolved_target) {
            Ok(result) => return Some(result),
            Err(reason) => {
                tracing::warn!(
                    path = %candidate.display(),
                    %reason,
                    "Ignoring invalid STRM mediainfo sidecar; falling back to probe"
                );
            }
        }
    }
    None
}

/// Parse an Emby `MediaSources`/`MediaSourceInfo` or `ffprobe` JSON sidecar
/// into a normalized `ProbeResult`.
pub fn parse_mediainfo_sidecar(raw: &[u8], resolved_target: &str) -> Result<ProbeResult, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "mediainfo sidecar root must be a JSON object".to_string())?;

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

    Err("unrecognized mediainfo sidecar schema (expected MediaSources, MediaStreams, or ffprobe streams)".to_string())
}

fn parse_emby_media_source_sidecar(
    value: &Value,
    resolved_target: &str,
) -> Result<ProbeResult, String> {
    let mut source_info: MediaSourceInfo = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid Emby MediaSourceInfo: {error}"))?;
    let has_av = source_info.media_streams.iter().any(|stream| {
        matches!(
            stream.stream_type,
            Some(MediaStreamType::Video | MediaStreamType::Audio)
        )
    });
    if !has_av {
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
        let attached_pic = obj
            .get("disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0;
        if attached_pic {
            continue;
        }
        let stream_type = match obj.get("codec_type").and_then(Value::as_str) {
            Some("video") => MediaStreamType::Video,
            Some("audio") => MediaStreamType::Audio,
            Some("subtitle") => MediaStreamType::Subtitle,
            _ => continue,
        };
        let index = obj
            .get("index")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(fallback_idx as i32);
        let codec = obj
            .get("codec_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|c| normalize_codec_name(c).to_string());
        let disposition = obj.get("disposition").and_then(Value::as_object);
        let is_default = disposition
            .and_then(|d| d.get("default"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0;
        let is_forced = disposition
            .and_then(|d| d.get("forced"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0;

        let mut ms = MediaStream {
            index,
            stream_type: Some(stream_type.clone()),
            codec,
            is_default,
            is_forced,
            ..Default::default()
        };

        if let Some(tags) = obj.get("tags").and_then(Value::as_object) {
            ms.language = tags
                .get("language")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            ms.title = tags
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }

        match stream_type {
            MediaStreamType::Video => {
                ms.width = obj
                    .get("width")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                ms.height = obj
                    .get("height")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                ms.profile = obj
                    .get("profile")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                ms.level = obj
                    .get("level")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .and_then(codec_level);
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
                ms.video_range = obj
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
                if let Some(side_data) = obj.get("side_data_list").and_then(Value::as_array) {
                    for entry in side_data {
                        if let Some(p) = entry
                            .get("dv_profile")
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok())
                        {
                            dovi_profile = Some(p);
                            ms.video_range_type = Some(format!("DoviProfile{p}"));
                            break;
                        }
                    }
                }
            }
            MediaStreamType::Audio => {
                ms.channels = obj
                    .get("channels")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                ms.sample_rate = obj.get("sample_rate").and_then(json_as_i32);
                ms.channel_layout = obj
                    .get("channel_layout")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| channel_layout_label(ms.channels));
                ms.profile = obj
                    .get("profile")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                ms.bit_rate = obj.get("bit_rate").and_then(json_as_i32);
            }
            MediaStreamType::Subtitle => {
                ms.delivery_method = Some(SubtitleDeliveryMethod::Embed);
                let is_text = ms.codec.as_deref().is_some_and(is_text_subtitle_codec);
                ms.is_text_subtitle_stream = is_text;
                ms.supports_external_stream = is_text;
            }
            _ => {}
        }

        streams.push(ms);
    }

    let has_av = streams.iter().any(|stream| {
        matches!(
            stream.stream_type,
            Some(MediaStreamType::Video | MediaStreamType::Audio)
        )
    });
    if !has_av {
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
    use ffmpeg_next::codec::profile::{AAC, Profile};

    #[test]
    fn preserves_aac_lc_profile_and_positive_video_levels() {
        assert_eq!(audio_profile_name(Profile::AAC(AAC::Low)), Some("LC"));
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
    fn strm_sidecar_candidates_only_match_strm_files() {
        let mkv = strm_mediainfo_sidecar_candidates(Path::new("/media/Movie.mkv"));
        assert!(mkv.is_empty());

        let strm = strm_mediainfo_sidecar_candidates(Path::new("/media/三体.strm"));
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
            "linger-strm-sidecar-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let strm_path = dir.join("Demo (2024).strm");
        std::fs::write(&strm_path, "https://cdn.example.invalid/demo.mkv").unwrap();
        let sidecar_path = dir.join("Demo (2024)-mediainfo.json");

        std::fs::write(&sidecar_path, "{broken json").unwrap();
        assert!(
            probe_strm_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv")
                .await
                .is_none()
        );

        std::fs::write(
            &sidecar_path,
            r#"{"format":{"format_name":"mp4","duration":"120.0","size":"120000000","bit_rate":"8000000"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080}]}"#,
        )
        .unwrap();
        let loaded =
            probe_strm_mediainfo_sidecar(&strm_path, "https://cdn.example.invalid/demo.mkv")
                .await
                .expect("valid sidecar should parse");
        assert_eq!(loaded.run_time_ticks, Some(1_200_000_000));
        assert_eq!(loaded.source_info.media_streams[0].width, Some(1920));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
