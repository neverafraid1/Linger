//! FFmpeg command-line argument builder.
//!
//! Constructs FFmpeg CLI arguments from high-level transcode parameters.
//! All hardware acceleration and codec selection logic lives here.

use std::path::{Path, PathBuf};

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
    /// HLS output directory (for segmented HLS)
    pub hls_output_dir: Option<PathBuf>,
    /// Play session ID (used for HLS segment naming)
    pub play_session_id: Option<String>,
    /// Whether to copy timestamps from input
    pub copy_timestamps: bool,
}

/// Build FFmpeg arguments for direct stream output (stdout pipe).
///
/// Returns a Vec of argument strings ready to pass to `tokio::process::Command`.
pub fn build_stream_args(params: &TranscodeParams) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();

    // Seek before input for efficiency
    if let Some(start) = params.start_time_secs {
        args.extend(["-ss".into(), format!("{start:.3}")]);
    }

    append_hardware_input_args(&mut args, params);

    // Input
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

            // Video bitrate
            if let Some(br) = params.video_bitrate {
                args.extend(["-b:v".into(), format!("{br}k")]);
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
    if params.copy_timestamps {
        args.extend(["-copyts".into()]);
    }

    // Output format
    args.extend(["-f".into(), params.container.clone()]);

    // Misc flags
    args.extend([
        "-y".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "warning".into(),
    ]);

    // Output to stdout
    args.push("pipe:1".into());

    args
}

/// Build FFmpeg arguments for HLS segmented output.
pub fn build_hls_args(params: &TranscodeParams, output_dir: &Path) -> Vec<String> {
    let mut args = build_stream_args(&TranscodeParams {
        container: "hls".into(),
        ..params.clone()
    });

    // Remove the final "pipe:1" — HLS writes to files
    args.pop();

    // HLS output is consumed at playback speed.  Without input pacing FFmpeg
    // can encode an entire VOD file ahead of the player, consuming CPU and
    // accumulating segment files far faster than they can be served.
    if let Some(input_index) = args.iter().position(|arg| arg == "-i") {
        args.insert(input_index, "-re".into());
    }

    let seg_duration = params.hls_segment_duration.unwrap_or(6);
    let session_id = params.play_session_id.as_deref().unwrap_or("default");

    let segment_path = output_dir
        .join(format!("{session_id}_%05d.ts"))
        .display()
        .to_string();
    let playlist_path = output_dir
        .join(format!("{session_id}.m3u8"))
        .display()
        .to_string();

    args.extend([
        "-hls_time".into(),
        seg_duration.to_string(),
        "-hls_list_size".into(),
        // Keep a small rolling window.  The extra delete threshold leaves a
        // grace period for clients that are one or two segments behind.
        "12".into(),
        "-hls_delete_threshold".into(),
        "3".into(),
        "-hls_flags".into(),
        "independent_segments+delete_segments".into(),
        "-hls_segment_filename".into(),
        segment_path,
        playlist_path,
    ]);

    args
}

fn scale_filter(max_width: Option<u32>, max_height: Option<u32>) -> Option<String> {
    match (max_width, max_height) {
        (Some(width), Some(height)) => Some(format!(
            "scale='min({width},iw)':'min({height},ih)':force_original_aspect_ratio=decrease"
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
    let uses_hardware_decoder = params
        .source_video_codec
        .as_deref()
        .map(|codec| backend.can_decode(codec))
        .unwrap_or(false);
    if !uses_hardware_decoder {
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
        HardwareAcceleration::VideoToolbox => args.extend([
            "-hwaccel".into(),
            "videotoolbox".into(),
            "-hwaccel_output_format".into(),
            "videotoolbox".into(),
        ]),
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
            let scale = cuda_scale_filter(params.max_width, params.max_height)
                .unwrap_or_else(|| "scale_cuda=passthrough=0".into());
            Some(format!("{}{}", prefix.unwrap_or_default(), scale))
        }
        // QSV can retain GPU frames end-to-end when no resize is requested.
        // vpp_qsv cannot express the existing aspect-ratio clamp without
        // changing output geometry, so resize requests explicitly download,
        // use the established software scaler, then upload before QSV encode.
        HardwareAcceleration::Qsv => {
            if source_is_hardware_decodable && scale.is_none() {
                None
            } else if source_is_hardware_decodable {
                Some(format!(
                    "hwdownload,format=nv12,{},hwupload=extra_hw_frames=64",
                    scale.unwrap_or_else(|| "null".into())
                ))
            } else {
                Some(format!(
                    "format=nv12,hwupload=extra_hw_frames=64,{}",
                    scale.unwrap_or_else(|| "null".into())
                ))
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

fn cuda_scale_filter(max_width: Option<u32>, max_height: Option<u32>) -> Option<String> {
    match (max_width, max_height) {
        (Some(width), Some(height)) => Some(format!(
            "scale_cuda=w={width}:h={height}:force_original_aspect_ratio=decrease:force_divisible_by=2"
        )),
        (Some(width), None) => Some(format!("scale_cuda=w={width}:h=-2")),
        (None, Some(height)) => Some(format!("scale_cuda=w=-2:h={height}")),
        (None, None) => None,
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
    if let Some(profile) = params
        .video_profile_limit
        .as_deref()
        .and_then(|profile| ffmpeg_profile(encoder, profile))
    {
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
        ("libx264", "AvcProfileConstrainedBaseline") => Some("constrained_baseline"),
        ("libx264", "AvcProfileBaseline") => Some("baseline"),
        ("libx264", "AvcProfileMain") => Some("main"),
        ("libx264", "AvcProfileExtended") => Some("extended"),
        ("libx264", "AvcProfileConstrainedHigh") => Some("constrained_high"),
        ("libx264", "AvcProfileProgressiveHigh") => Some("progressive_high"),
        ("libx264", "AvcProfileHigh") => Some("high"),
        ("libx264", "AvcProfileHigh10") => Some("high10"),
        ("libx264", "AvcProfileHigh422") => Some("high422"),
        ("libx264", "AvcProfileHigh444") => Some("high444"),
        ("libx265", "HevcProfileMain") => Some("main"),
        ("libx265", "HevcProfileMain10") => Some("main10"),
        ("libx265", "HevcProfileMainSP") => Some("mainstillpicture"),
        ("libx265", "HevcProfileMainRext") => Some("rext"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn hls_args_are_paced_and_keep_a_bounded_segment_window() {
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            ..Default::default()
        };
        let args = build_hls_args(&params, Path::new("/tmp/linger-hls"));
        let input_pos = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[input_pos - 1], "-re");
        assert!(args.windows(2).any(|pair| pair == ["-hls_list_size", "12"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-hls_delete_threshold", "3"])
        );
        assert!(
            args.windows(2)
                .any(|pair| { pair == ["-hls_flags", "independent_segments+delete_segments"] })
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
            "hwdownload,format=nv12,scale='min(1280,iw)':-2,hwupload=extra_hw_frames=64"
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
}
