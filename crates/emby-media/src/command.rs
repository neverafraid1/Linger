//! FFmpeg command-line argument builder.
//!
//! Constructs FFmpeg CLI arguments from high-level transcode parameters.
//! All hardware acceleration and codec selection logic lives here.

use std::path::Path;

use crate::hardware::HardwareAcceleration;

/// Parameters for a transcode operation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscodeParams {
    /// Input path or URL
    pub input: String,
    /// Target video codec (e.g. "h264", "hevc", "copy")
    pub video_codec: Option<String>,
    /// Target audio codec (e.g. "aac", "ac3", "copy")
    pub audio_codec: Option<String>,
    /// Maximum output width (height scaled proportionally)
    pub max_width: Option<u32>,
    /// Maximum output height
    pub max_height: Option<u32>,
    /// Target video bitrate in kbps
    pub video_bitrate: Option<u32>,
    /// Target audio bitrate in kbps
    pub audio_bitrate: Option<u32>,
    /// Number of audio channels
    pub audio_channels: Option<u32>,
    /// Audio sample rate in Hz
    pub audio_sample_rate: Option<u32>,
    /// Output container format (e.g. "mp4", "matroska", "hls", "mpegts")
    pub container: String,
    /// Start position in seconds (for seeking)
    pub start_time_secs: Option<f64>,
    /// Video stream index to select
    pub video_stream_index: Option<i32>,
    /// Audio stream index to select
    pub audio_stream_index: Option<i32>,
    /// Subtitle stream index (-1 = none)
    pub subtitle_stream_index: Option<i32>,
    /// Hardware backend selected by the startup self-test.
    pub hw_accel: Option<HardwareAcceleration>,
    /// Source video codec, used to avoid forcing a hardware decoder for an
    /// unsupported source while still allowing a hardware encoder.
    pub source_video_codec: Option<String>,
    /// Configured preset for software H.264/H.265 encoders.
    pub video_preset: Option<String>,
    /// Configured constant rate factor for software H.264/H.265 encoders.
    pub video_constant_rate_factor: Option<u8>,
    /// Whether the configured encoder should use ABR instead of CRF.
    pub video_use_abr_mode: Option<bool>,
    /// Optional encoder thread limit. Zero means automatic selection.
    pub video_thread_count: Option<u16>,
    /// Emby profile-limit value for the configured encoder.
    pub video_profile_limit: Option<String>,
    /// Extra libx264 parameters supplied by the encoder configuration.
    pub video_x264_options: Option<String>,
    /// HLS segment duration in seconds
    pub hls_segment_duration: Option<u32>,
    /// Optional client-selected MPEG-TS PTS at the HLS seek position.
    pub hls_timestamp_map: Option<i64>,
    /// Play session ID (used for HLS segment naming)
    pub play_session_id: Option<String>,
    /// Whether to copy timestamps from input
    pub copy_timestamps: bool,
}

pub const REMOTE_IO_TIMEOUT_MICROS: &str = "30000000";

/// The same instant on the absolute WebVTT timeline and the 33-bit TS clock.
/// FFmpeg input seeks and WebVTT cue times both have millisecond precision here.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HlsClock {
    pub local_ms: u64,
    pub mpegts: i64,
}

impl HlsClock {
    const PTS_PER_SECOND: i64 = 90_000;
    const PTS_WRAP: i64 = 1 << 33;

    pub fn new(start_time_secs: Option<f64>, timestamp_map: Option<i64>) -> Self {
        let local_ms = start_time_secs
            .filter(|start| start.is_finite() && *start > 0.0)
            .map(|start| (start * 1_000.0).round() as u64)
            .unwrap_or_default();
        let mpegts = timestamp_map
            .filter(|pts| (0..Self::PTS_WRAP).contains(pts))
            .unwrap_or_else(|| {
                let pts = i128::from(local_ms) * i128::from(Self::PTS_PER_SECOND / 1_000);
                (pts % i128::from(Self::PTS_WRAP)) as i64
            });
        Self { local_ms, mpegts }
    }

    pub fn start_time_secs(self) -> Option<f64> {
        (self.local_ms > 0).then_some(self.local_ms as f64 / 1_000.0)
    }

    fn output_offset(self) -> String {
        format!("{:.6}", self.mpegts as f64 / Self::PTS_PER_SECOND as f64)
    }
}

/// Limit network reads only for supported protocols. RTMP has distinct timeout semantics.
pub fn supports_rw_timeout(input: &str) -> bool {
    input
        .trim_start()
        .split_once("://")
        .is_some_and(|(scheme, _)| {
            ["http", "https", "tcp", "tls"]
                .iter()
                .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        })
}

/// Translate an HTTP container extension only at the FFmpeg output boundary.
pub fn ffmpeg_container_name(container: &str) -> String {
    let normalized = container.trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        // Emby clients commonly encode output containers by file extension
        // (`.ts`, `.mkv`, `.m4v`), while FFmpeg expects muxer names.
        "ts" | "m2ts" | "mts" => "mpegts".to_string(),
        "mkv" => "matroska".to_string(),
        "aac" => "adts".to_string(),
        "m4a" | "m4v" => "mp4".to_string(),
        _ => normalized,
    }
}

/// Build FFmpeg arguments for direct stream output (stdout pipe).
///
/// Returns a Vec of argument strings ready to pass to `tokio::process::Command`.
pub fn build_stream_args(params: &TranscodeParams) -> Vec<String> {
    build_args(params, OutputMode::Pipe)
}

enum OutputMode<'a> {
    Pipe,
    Hls {
        output_dir: &'a Path,
        storage_id: &'a str,
    },
}

pub fn build_hls_args(params: &TranscodeParams, output_dir: &Path) -> Vec<String> {
    build_hls_output_args(
        params,
        output_dir,
        params.play_session_id.as_deref().unwrap_or("default"),
    )
}

pub(crate) fn build_hls_output_args(
    params: &TranscodeParams,
    output_dir: &Path,
    storage_id: &str,
) -> Vec<String> {
    build_args(
        params,
        OutputMode::Hls {
            output_dir,
            storage_id,
        },
    )
}

fn build_args(params: &TranscodeParams, mode: OutputMode<'_>) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let clock = HlsClock::new(params.start_time_secs, params.hls_timestamp_map);
    let hls = matches!(mode, OutputMode::Hls { .. });
    let seek = if hls {
        clock.start_time_secs()
    } else {
        params.start_time_secs
    };

    // Seek before input for efficiency (ignore non-positive / non-finite offsets)
    if let Some(start) = seek.filter(|start| start.is_finite() && *start > 0.0) {
        args.extend(["-ss".into(), format!("{start:.3}")]);
    }

    append_hardware_input_args(&mut args, params);

    if supports_rw_timeout(&params.input) {
        args.extend(["-rw_timeout".into(), REMOTE_IO_TIMEOUT_MICROS.into()]);
    }
    if hls {
        args.extend([
            "-readrate".into(),
            "2.0".into(),
            "-readrate_initial_burst".into(),
            "30".into(),
        ]);
    }
    args.extend(["-i".into(), params.input.clone()]);

    // Once any explicit `-map` is present FFmpeg disables automatic stream
    // selection. Keep the default stream of the other media type when a
    // client selects only an audio or video index; otherwise an audio-only
    // selection would silently produce a video-less response (and vice
    // versa). The trailing `?` keeps audio-only/video-only sources valid.
    if let Some(vi) = params.video_stream_index {
        args.extend(["-map".into(), format!("0:{vi}")]);
    } else if params.audio_stream_index.is_some() {
        args.extend(["-map".into(), "0:v:0?".into()]);
    }
    if let Some(ai) = params.audio_stream_index {
        args.extend(["-map".into(), format!("0:{ai}")]);
    } else if params.video_stream_index.is_some() {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }

    // Video codec
    match params.video_codec.as_deref() {
        Some("copy") | None => {
            args.extend(["-c:v".into(), "copy".into()]);
        }
        Some(codec) => {
            // Hardware-accelerated encoding
            let encoder = resolve_video_encoder(codec, params.hw_accel);
            args.extend(["-c:v".into(), encoder.clone()]);
            append_software_encoder_options(&mut args, &encoder, params);

            // Resolution scaling
            if let Some(scale) = video_filter(params) {
                args.extend(["-vf".into(), scale]);
            }

            // Video bitrate: in software CRF mode (libx264/libx265 with CRF and
            // ABR disabled), omit `-b:v` so x264/x265 stay in capped-CRF mode
            // rather than switching to ABR, while retaining `-maxrate`/`-bufsize`.
            if let Some(br) = params.video_bitrate {
                let software_crf_mode = matches!(encoder.as_str(), "libx264" | "libx265")
                    && !params.video_use_abr_mode.unwrap_or(false)
                    && params.video_constant_rate_factor.is_some();
                if !software_crf_mode {
                    args.extend(["-b:v".into(), format!("{br}k")]);
                }
                args.extend(["-maxrate".into(), format!("{}k", br.saturating_mul(2))]);
                args.extend(["-bufsize".into(), format!("{}k", br.saturating_mul(4))]);
            }
        }
    }

    // Audio codec
    match params.audio_codec.as_deref() {
        Some("copy") => {
            args.extend(["-c:a".into(), "copy".into()]);
        }
        Some(codec) => {
            args.extend(["-c:a".into(), codec.into()]);
            if let Some(br) = params.audio_bitrate {
                args.extend(["-b:a".into(), format!("{br}k")]);
            }
            if let Some(ch) = params.audio_channels {
                args.extend(["-ac".into(), ch.to_string()]);
            }
            if let Some(sr) = params.audio_sample_rate {
                args.extend(["-ar".into(), sr.to_string()]);
            }
        }
        None => {
            args.extend(["-c:a".into(), "aac".into()]);
            args.extend(["-b:a".into(), "128k".into()]);
        }
    }

    // No subtitle encoding for stream output
    args.extend(["-sn".into()]);

    // Timestamp handling
    if !hls && params.copy_timestamps {
        args.extend(["-copyts".into()]);
    }

    // Output format
    let muxer = if hls {
        "hls".into()
    } else {
        ffmpeg_container_name(&params.container)
    };
    let fragmented = matches!(muxer.as_str(), "mp4" | "mov");
    args.extend(["-f".into(), muxer]);
    if fragmented {
        args.extend([
            "-movflags".into(),
            "frag_keyframe+empty_moov+default_base_moof".into(),
        ]);
    }

    // Misc flags
    args.extend([
        "-y".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "warning".into(),
    ]);

    let OutputMode::Hls {
        output_dir,
        storage_id,
    } = mode
    else {
        args.push("pipe:1".into());
        return args;
    };
    let seg_duration = params.hls_segment_duration.unwrap_or(6);
    let segment_path = output_dir
        .join(format!("{storage_id}_%05d.ts"))
        .display()
        .to_string();
    let playlist_path = output_dir
        .join(format!("{storage_id}.m3u8"))
        .display()
        .to_string();

    // The inner MPEG-TS muxer can independently shift negative decode
    // timestamps (e.g. B-frames) even with zero mux delay on the HLS muxer.
    args.extend([
        "-muxdelay".into(),
        "0".into(),
        "-muxpreload".into(),
        "0".into(),
        "-avoid_negative_ts".into(),
        "disabled".into(),
        "-hls_segment_options".into(),
        "mpegts_copyts=1:avoid_negative_ts=disabled".into(),
        "-output_ts_offset".into(),
        clock.output_offset(),
        "-hls_time".into(),
        seg_duration.to_string(),
        "-hls_playlist_type".into(),
        "event".into(),
        "-hls_list_size".into(),
        "0".into(),
        "-hls_flags".into(),
        "independent_segments+temp_file".into(),
        "-hls_segment_filename".into(),
        segment_path,
        playlist_path,
    ]);

    args
}

fn scale_filter(max_width: Option<u32>, max_height: Option<u32>) -> Option<String> {
    match (max_width, max_height) {
        (Some(width), Some(height)) => Some(format!(
            "scale='min({width},iw)':'min({height},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
        )),
        (Some(width), None) => Some(format!("scale='min({width},iw)':-2")),
        (None, Some(height)) => Some(format!("scale=-2:'min({height},ih)'")),
        (None, None) => None,
    }
}

fn append_hardware_input_args(args: &mut Vec<String>, params: &TranscodeParams) {
    let Some(backend) = params.hw_accel else {
        return;
    };
    if matches!(params.video_codec.as_deref(), None | Some("copy")) {
        return;
    }
    let uses_hardware_decoder = params
        .source_video_codec
        .as_deref()
        .map(|codec| backend.can_decode(codec))
        .unwrap_or(false);
    if !uses_hardware_decoder {
        // Software decode + hardware encode still requires initializing the
        // VAAPI/QSV device so `hwupload` has a hardware device context.
        match backend {
            HardwareAcceleration::Vaapi => {
                args.extend(["-vaapi_device".into(), "/dev/dri/renderD128".into()])
            }
            HardwareAcceleration::Qsv => {
                args.extend(["-qsv_device".into(), "/dev/dri/renderD128".into()])
            }
            HardwareAcceleration::Nvenc | HardwareAcceleration::VideoToolbox => {}
        }
        return;
    }
    match backend {
        HardwareAcceleration::Nvenc => args.extend([
            "-hwaccel".into(),
            "cuda".into(),
            "-hwaccel_output_format".into(),
            "cuda".into(),
        ]),
        HardwareAcceleration::Vaapi => args.extend([
            "-hwaccel".into(),
            "vaapi".into(),
            "-hwaccel_device".into(),
            "/dev/dri/renderD128".into(),
            "-hwaccel_output_format".into(),
            "vaapi".into(),
        ]),
        HardwareAcceleration::Qsv => args.extend([
            "-qsv_device".into(),
            "/dev/dri/renderD128".into(),
            "-hwaccel".into(),
            "qsv".into(),
            "-hwaccel_output_format".into(),
            "qsv".into(),
        ]),
        // Keep VideoToolbox output in software pixel format so CPU `scale`
        // filters negotiate cleanly before `h264_videotoolbox`/`hevc_videotoolbox`.
        HardwareAcceleration::VideoToolbox => {
            args.extend(["-hwaccel".into(), "videotoolbox".into()])
        }
    }
}

fn video_filter(params: &TranscodeParams) -> Option<String> {
    let scale = scale_filter(params.max_width, params.max_height);
    let Some(backend) = params.hw_accel else {
        return scale;
    };
    let source_is_hardware_decodable = params
        .source_video_codec
        .as_deref()
        .map(|codec| backend.can_decode(codec))
        .unwrap_or(false);
    let target_is_8bit = params.video_codec.as_deref().is_some_and(|codec| {
        codec.eq_ignore_ascii_case("h264") || codec.eq_ignore_ascii_case("avc")
    });

    match backend {
        HardwareAcceleration::Vaapi => {
            let prefix = (!source_is_hardware_decodable).then_some("format=nv12,hwupload,");
            Some(format!(
                "{}{}",
                prefix.unwrap_or_default(),
                vaapi_scale_filter(params.max_width, params.max_height)
            ))
        }
        HardwareAcceleration::Nvenc => {
            let prefix = (!source_is_hardware_decodable).then_some("hwupload_cuda,");
            let scale = cuda_scale_filter(params.max_width, params.max_height, target_is_8bit);
            Some(format!("{}{}", prefix.unwrap_or_default(), scale))
        }
        // QSV can retain GPU frames end-to-end when no resize is requested,
        // converting 10-bit P010 surfaces to 8-bit NV12 via vpp_qsv when
        // targeting H.264. For software-decoded inputs, run CPU `scale` BEFORE
        // `format=nv12,hwupload` so we never feed QSV hardware frames to the
        // software scaler.
        HardwareAcceleration::Qsv => {
            if source_is_hardware_decodable && scale.is_none() {
                target_is_8bit.then(|| "vpp_qsv=format=nv12".into())
            } else if source_is_hardware_decodable {
                Some(format!(
                    "vpp_qsv=format=nv12,hwdownload,format=nv12,{},hwupload=extra_hw_frames=64",
                    scale.unwrap_or_else(|| "null".into())
                ))
            } else if let Some(scale) = scale {
                Some(format!("{scale},format=nv12,hwupload=extra_hw_frames=64"))
            } else {
                Some("format=nv12,hwupload=extra_hw_frames=64".into())
            }
        }
        HardwareAcceleration::VideoToolbox => scale,
    }
}

fn vaapi_scale_filter(max_width: Option<u32>, max_height: Option<u32>) -> String {
    match (max_width, max_height) {
        (Some(width), Some(height)) => format!(
            "scale_vaapi=w={width}:h={height}:force_original_aspect_ratio=decrease:force_divisible_by=2:format=nv12"
        ),
        (Some(width), None) => format!("scale_vaapi=w={width}:h=-2:format=nv12"),
        (None, Some(height)) => format!("scale_vaapi=w=-2:h={height}:format=nv12"),
        (None, None) => "scale_vaapi=format=nv12".into(),
    }
}

fn cuda_scale_filter(max_width: Option<u32>, max_height: Option<u32>, force_nv12: bool) -> String {
    let fmt_suffix = if force_nv12 { ":format=nv12" } else { "" };
    match (max_width, max_height) {
        (Some(width), Some(height)) => format!(
            "scale_cuda=w={width}:h={height}:force_original_aspect_ratio=decrease:force_divisible_by=2{fmt_suffix}"
        ),
        (Some(width), None) => format!("scale_cuda=w={width}:h=-2{fmt_suffix}"),
        (None, Some(height)) => format!("scale_cuda=w=-2:h={height}{fmt_suffix}"),
        (None, None) if force_nv12 => "scale_cuda=format=nv12".into(),
        (None, None) => "scale_cuda=passthrough=0".into(),
    }
}

/// Resolve the actual FFmpeg encoder name for a given codec + hardware acceleration.
fn resolve_video_encoder(codec: &str, hw_accel: Option<HardwareAcceleration>) -> String {
    if let Some(encoder) = hw_accel.and_then(|backend| backend.encoder_for(codec)) {
        return encoder.into();
    }
    match codec {
        "h264" => "libx264".into(),
        "hevc" => "libx265".into(),
        "vp8" => "libvpx".into(),
        "vp9" => "libvpx-vp9".into(),
        "av1" => "libaom-av1".into(),
        other => other.into(),
    }
}

fn append_software_encoder_options(
    args: &mut Vec<String>,
    encoder: &str,
    params: &TranscodeParams,
) {
    if !matches!(encoder, "libx264" | "libx265") {
        return;
    }

    if let Some(preset) = params
        .video_preset
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        args.extend(["-preset".into(), preset.into()]);
    }
    if !params.video_use_abr_mode.unwrap_or(false)
        && let Some(crf) = params.video_constant_rate_factor
    {
        args.extend(["-crf".into(), crf.to_string()]);
    }
    if let Some(thread_count) = params.video_thread_count {
        args.extend(["-threads".into(), thread_count.to_string()]);
    }
    let resolved_profile = params
        .video_profile_limit
        .as_deref()
        .and_then(|profile| ffmpeg_profile(encoder, profile));
    if encoder == "libx264" && !matches!(resolved_profile, Some("high10" | "high422" | "high444")) {
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    }
    if let Some(profile) = resolved_profile {
        args.extend(["-profile:v".into(), profile.into()]);
    }
    if encoder == "libx264"
        && let Some(options) = params
            .video_x264_options
            .as_deref()
            .filter(|value| !value.is_empty())
    {
        args.extend(["-x264-params".into(), options.into()]);
    }
}

fn ffmpeg_profile<'a>(encoder: &str, profile: &'a str) -> Option<&'a str> {
    match (encoder, profile) {
        ("libx264", "AvcProfileBaseline") => Some("baseline"),
        ("libx264", "AvcProfileMain") => Some("main"),
        ("libx264", "AvcProfileHigh") => Some("high"),
        ("libx264", "AvcProfileHigh10") => Some("high10"),
        ("libx264", "AvcProfileHigh422") => Some("high422"),
        ("libx264", "AvcProfileHigh444") => Some("high444"),
        ("libx265", "HevcProfileMain") => Some("main"),
        ("libx265", "HevcProfileMain10") => Some("main10"),
        ("libx265", "HevcProfileMainSP") => Some("mainstillpicture"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_pipe_muxers_match_the_requested_container() {
        for (container, muxer, fragmented) in [(".aac", "adts", false), (".m4a", "mp4", true)] {
            let args = build_stream_args(&TranscodeParams {
                input: "audio.flac".into(),
                audio_codec: Some("aac".into()),
                container: container.into(),
                ..Default::default()
            });
            assert!(args.windows(2).any(|pair| pair == ["-f", muxer]));
            assert_eq!(
                args.windows(2).any(|pair| {
                    pair == ["-movflags", "frag_keyframe+empty_moov+default_base_moof"]
                }),
                fragmented
            );
            assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        }
    }

    #[test]
    fn network_timeout_is_an_input_option_for_stream_and_hls() {
        for (input, expected) in [
            ("https://host/movie", true),
            ("HTTP://host/movie", true),
            ("tcp://host:9000", true),
            ("rtmp://host/live", false),
            ("/media/movie.mkv", false),
        ] {
            let params = TranscodeParams {
                input: input.into(),
                ..Default::default()
            };
            for args in [
                build_stream_args(&params),
                build_hls_args(&params, Path::new(".")),
            ] {
                let input_index = args.iter().position(|arg| arg == "-i").unwrap();
                assert_eq!(
                    args[..input_index]
                        .windows(2)
                        .any(|w| w == ["-rw_timeout", "30000000"]),
                    expected,
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn unsupported_profiles_are_omitted() {
        for profile in [
            "AvcProfileConstrainedBaseline",
            "AvcProfileExtended",
            "AvcProfileConstrainedHigh",
            "AvcProfileProgressiveHigh",
        ] {
            assert_eq!(ffmpeg_profile("libx264", profile), None);
        }
        assert_eq!(ffmpeg_profile("libx265", "HevcProfileMainRext"), None);
        assert_eq!(ffmpeg_profile("libx264", "AvcProfileHigh"), Some("high"));
        assert_eq!(
            ffmpeg_profile("libx265", "HevcProfileMain10"),
            Some("main10")
        );
    }

    #[test]
    fn stream_args_copy_video() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("copy".into()),
            audio_codec: Some("aac".into()),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        assert!(args.contains(&"-c:v".into()));
        let vi = args.iter().position(|a| a == "-c:v").unwrap();
        assert_eq!(args[vi + 1], "copy");
        assert!(args.last() == Some(&"pipe:1".into()));
    }

    #[test]
    fn stream_args_transcode_h264() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            video_bitrate: Some(4000),
            max_width: Some(1920),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        assert!(args.contains(&"libx264".into()));
        assert!(args.contains(&"-b:v".into()));
        assert!(args.contains(&"4000k".into()));
        assert!(args.contains(&"-vf".into()));
    }

    #[test]
    fn stream_args_with_seek() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            start_time_secs: Some(120.5),
            video_codec: Some("copy".into()),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        let ss_pos = args.iter().position(|a| a == "-ss").unwrap();
        assert_eq!(args[ss_pos + 1], "120.500");
        // -ss must come before -i
        let i_pos = args.iter().position(|a| a == "-i").unwrap();
        assert!(ss_pos < i_pos);
    }

    #[test]
    fn selecting_one_stream_type_keeps_the_other_default_stream() {
        let audio_selected = build_stream_args(&TranscodeParams {
            input: "/media/movie.mkv".into(),
            audio_stream_index: Some(2),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            audio_selected
                .windows(2)
                .any(|pair| pair == ["-map", "0:v:0?"])
        );
        assert!(
            audio_selected
                .windows(2)
                .any(|pair| pair == ["-map", "0:2"])
        );

        let video_selected = build_stream_args(&TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_stream_index: Some(1),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            video_selected
                .windows(2)
                .any(|pair| pair == ["-map", "0:1"])
        );
        assert!(
            video_selected
                .windows(2)
                .any(|pair| pair == ["-map", "0:a:0?"])
        );
    }

    #[test]
    fn hls_clock_wraps_only_the_ts_timestamp() {
        let clock = HlsClock::new(Some(96_000.125), None);
        assert_eq!(clock.local_ms, 96_000_125);
        assert_eq!(clock.mpegts, 8_640_011_250 - (1_i64 << 33));
        assert_eq!(HlsClock::new(Some(f64::NAN), None), HlsClock::default());
    }

    #[test]
    fn hls_anchors_video_pts_to_the_webvtt_clock_once() {
        for (start, map, offset) in [
            (None, None, "0.000000"),
            (Some(30.0), None, "30.000000"),
            (Some(30.0), Some(112_500), "1.250000"),
            (Some(30.0), Some(0), "0.000000"),
        ] {
            let params = TranscodeParams {
                input: "movie.mp4".into(),
                video_codec: Some("h264".into()),
                start_time_secs: start,
                hls_timestamp_map: map,
                copy_timestamps: true,
                ..Default::default()
            };
            let args = build_hls_args(&params, Path::new("."));
            let option = |flag: &str| {
                args.windows(2)
                    .find(|pair| pair[0] == flag)
                    .map(|pair| pair[1].as_str())
            };
            assert_eq!(option("-ss"), start.map(|_| "30.000"));
            assert_eq!(option("-muxdelay"), Some("0"));
            assert_eq!(option("-muxpreload"), Some("0"));
            assert_eq!(option("-avoid_negative_ts"), Some("disabled"));
            assert_eq!(
                option("-hls_segment_options"),
                Some("mpegts_copyts=1:avoid_negative_ts=disabled")
            );
            assert_eq!(option("-output_ts_offset"), Some(offset));
            assert!(!args.iter().any(|arg| arg == "-copyts"));
            let direct = build_stream_args(&params);
            assert!(direct.iter().any(|arg| arg == "-copyts"));
            assert!(!direct.iter().any(|arg| arg == "-output_ts_offset"));
        }
    }

    #[test]
    fn hls_args_use_vod_event_playlist_and_burst_readrate() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            ..Default::default()
        };
        let args = build_hls_args(&params, Path::new("/tmp/linlang-hls"));
        let input_pos = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[input_pos - 4], "-readrate");
        assert_eq!(args[input_pos - 3], "2.0");
        assert_eq!(args[input_pos - 2], "-readrate_initial_burst");
        assert_eq!(args[input_pos - 1], "30");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-hls_playlist_type", "event"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-hls_list_size", "0"]));
        assert!(
            args.windows(2)
                .any(|pair| { pair == ["-hls_flags", "independent_segments+temp_file"] })
        );
    }

    #[test]
    fn hw_accel_nvenc() {
        assert_eq!(
            resolve_video_encoder("h264", Some(HardwareAcceleration::Nvenc)),
            "h264_nvenc"
        );
        assert_eq!(
            resolve_video_encoder("hevc", Some(HardwareAcceleration::VideoToolbox)),
            "hevc_videotoolbox"
        );
        assert_eq!(resolve_video_encoder("h264", None), "libx264");
        assert_eq!(resolve_video_encoder("vp8", None), "libvpx");
    }

    #[test]
    fn vaapi_transcode_keeps_decode_and_scale_on_the_gpu() {
        let args = build_stream_args(&TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            hw_accel: Some(HardwareAcceleration::Vaapi),
            max_width: Some(1280),
            max_height: Some(720),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(args.windows(2).any(|pair| pair == ["-hwaccel", "vaapi"]));
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "h264_vaapi"]));
        assert!(args.windows(2).any(|pair| {
            pair == [
                "-vf",
                "scale_vaapi=w=1280:h=720:force_original_aspect_ratio=decrease:force_divisible_by=2:format=nv12",
            ]
        }));
    }

    #[test]
    fn nvenc_uses_cuda_frames_and_preserves_aspect_ratio() {
        let args = build_stream_args(&TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("hevc".into()),
            source_video_codec: Some("h264".into()),
            hw_accel: Some(HardwareAcceleration::Nvenc),
            max_width: Some(1920),
            max_height: Some(1080),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-hwaccel_output_format", "cuda"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-c:v", "hevc_nvenc"]));
        assert!(args.windows(2).any(|pair| {
            pair == [
                "-vf",
                "scale_cuda=w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2",
            ]
        }));
    }

    #[test]
    fn qsv_resize_downloads_and_reuploads_hardware_frames() {
        let args = build_stream_args(&TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            max_width: Some(1280),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        let filter_index = args.iter().position(|argument| argument == "-vf").unwrap();
        assert_eq!(
            args[filter_index + 1],
            "vpp_qsv=format=nv12,hwdownload,format=nv12,scale='min(1280,iw)':-2,hwupload=extra_hw_frames=64"
        );
    }

    #[test]
    fn nvenc_h264_forces_nv12_format_for_10bit_inputs() {
        let scaled = build_stream_args(&TranscodeParams {
            input: "/media/hdr10.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            max_width: Some(1920),
            max_height: Some(1080),
            hw_accel: Some(HardwareAcceleration::Nvenc),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = scaled.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(
            scaled[vf_pos + 1],
            "scale_cuda=w=1920:h=1080:force_original_aspect_ratio=decrease:force_divisible_by=2:format=nv12"
        );

        let unscaled = build_stream_args(&TranscodeParams {
            input: "/media/hdr10.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            hw_accel: Some(HardwareAcceleration::Nvenc),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = unscaled.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(unscaled[vf_pos + 1], "scale_cuda=format=nv12");
    }

    #[test]
    fn qsv_unscaled_h264_uses_vpp_nv12_and_sw_decode_scales_before_hwupload() {
        let unscaled_hw = build_stream_args(&TranscodeParams {
            input: "/media/hdr10.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = unscaled_hw.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(unscaled_hw[vf_pos + 1], "vpp_qsv=format=nv12");

        let sw_scaled = build_stream_args(&TranscodeParams {
            input: "/media/mpeg4.avi".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("mpeg4".into()),
            max_width: Some(1280),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = sw_scaled.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(
            sw_scaled[vf_pos + 1],
            "scale='min(1280,iw)':-2,format=nv12,hwupload=extra_hw_frames=64"
        );

        let sw_unscaled = build_stream_args(&TranscodeParams {
            input: "/media/mpeg4.avi".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("mpeg4".into()),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = sw_unscaled.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(
            sw_unscaled[vf_pos + 1],
            "format=nv12,hwupload=extra_hw_frames=64"
        );
    }

    #[test]
    fn stream_args_scale_when_only_max_height_is_set() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            max_height: Some(1080),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        let filter_pos = args.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(args[filter_pos + 1], "scale=-2:'min(1080,ih)'");
    }

    #[test]
    fn extreme_bitrate_does_not_overflow_argument_building() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            video_bitrate: Some(u32::MAX),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        assert!(args.contains(&format!("{}k", u32::MAX)));
    }

    #[test]
    fn stream_args_apply_configured_x264_options() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            video_preset: Some("slow".into()),
            video_constant_rate_factor: Some(20),
            video_thread_count: Some(4),
            video_profile_limit: Some("AvcProfileHigh".into()),
            video_x264_options: Some("aq-mode=3".into()),
            container: "mpegts".into(),
            ..Default::default()
        };
        let args = build_stream_args(&params);
        assert!(args.windows(2).any(|pair| pair == ["-preset", "slow"]));
        assert!(args.windows(2).any(|pair| pair == ["-crf", "20"]));
        assert!(args.windows(2).any(|pair| pair == ["-threads", "4"]));
        assert!(args.windows(2).any(|pair| pair == ["-profile:v", "high"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-x264-params", "aq-mode=3"])
        );
    }

    #[test]
    fn vaapi_and_qsv_initialize_device_even_on_software_decode_fallback() {
        let vaapi_args = build_stream_args(&TranscodeParams {
            input: "/media/unprobed.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: None,
            hw_accel: Some(HardwareAcceleration::Vaapi),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            vaapi_args
                .windows(2)
                .any(|pair| pair == ["-vaapi_device", "/dev/dri/renderD128"]),
            "VAAPI SW-decode fallback must pass -vaapi_device: {vaapi_args:?}"
        );

        let qsv_args = build_stream_args(&TranscodeParams {
            input: "/media/mpeg4.avi".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("mpeg4".into()),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            qsv_args
                .windows(2)
                .any(|pair| pair == ["-qsv_device", "/dev/dri/renderD128"]),
            "QSV SW-decode fallback must pass -qsv_device: {qsv_args:?}"
        );
    }

    #[test]
    fn videotoolbox_omits_hwaccel_output_format_and_qsv_resize_converts_10bit_via_vpp_qsv() {
        let vt_args = build_stream_args(&TranscodeParams {
            input: "/media/4k.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            max_width: Some(1920),
            max_height: Some(1080),
            hw_accel: Some(HardwareAcceleration::VideoToolbox),
            container: "mpegts".into(),
            ..Default::default()
        });
        assert!(
            vt_args
                .windows(2)
                .any(|pair| pair == ["-hwaccel", "videotoolbox"])
        );
        assert!(
            !vt_args.iter().any(|a| a == "-hwaccel_output_format"),
            "VideoToolbox must not emit -hwaccel_output_format when CPU scale filter is used: {vt_args:?}"
        );

        let qsv_resize = build_stream_args(&TranscodeParams {
            input: "/media/hevc10.mkv".into(),
            video_codec: Some("h264".into()),
            source_video_codec: Some("hevc".into()),
            max_width: Some(1920),
            max_height: Some(1080),
            hw_accel: Some(HardwareAcceleration::Qsv),
            container: "mpegts".into(),
            ..Default::default()
        });
        let vf_pos = qsv_resize.iter().position(|a| a == "-vf").unwrap();
        assert!(
            qsv_resize[vf_pos + 1].starts_with("vpp_qsv=format=nv12,hwdownload"),
            "QSV HW-decode + resize must convert 10-bit surface via vpp_qsv=format=nv12 before hwdownload: {}",
            qsv_resize[vf_pos + 1]
        );
    }

    #[test]
    fn libx264_sets_yuv420p_divisible_by_2_scale_capped_crf_and_fragmented_mp4() {
        let args = build_stream_args(&TranscodeParams {
            input: "/media/hdr10.mkv".into(),
            video_codec: Some("h264".into()),
            video_constant_rate_factor: Some(21),
            video_bitrate: Some(4000),
            max_width: Some(1280),
            max_height: Some(720),
            container: "mp4".into(),
            ..Default::default()
        });
        assert!(
            args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]),
            "libx264 must emit -pix_fmt yuv420p: {args:?}"
        );
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        assert!(
            args[vf_pos + 1].contains("force_divisible_by=2"),
            "2D scale filter must include force_divisible_by=2: {}",
            args[vf_pos + 1]
        );
        assert!(
            !args.iter().any(|a| a == "-b:v"),
            "CRF mode must omit -b:v while keeping -maxrate/-bufsize: {args:?}"
        );
        assert!(args.windows(2).any(|pair| pair == ["-maxrate", "8000k"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-movflags", "frag_keyframe+empty_moov+default_base_moof"]),
            "Direct pipe mp4 must emit fragmented movflags: {args:?}"
        );
    }

    #[test]
    fn build_stream_args_ignores_non_positive_and_non_finite_start_times() {
        for bad_start in [-5.0, 0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let args = build_stream_args(&TranscodeParams {
                input: "/media/movie.mkv".into(),
                start_time_secs: Some(bad_start),
                container: "mpegts".into(),
                ..Default::default()
            });
            assert!(
                !args.iter().any(|a| a == "-ss"),
                "Invalid start_time_secs {bad_start:?} must not emit -ss: {args:?}"
            );
        }
    }
}
