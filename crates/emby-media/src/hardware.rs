//! Hardware acceleration primitives shared by startup detection, admin
//! settings updates, and FFmpeg command construction.

use std::path::Path;
use std::time::Duration;

use tracing::debug;

use crate::process::force_direct_media_network;

/// A hardware backend which has completed Linlang's startup self-test.
///
/// Keeping this as an enum rather than accepting arbitrary encoder names
/// makes command construction deterministic and prevents an environment value
/// from becoming an FFmpeg argument injection surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardwareAcceleration {
    Nvenc,
    Qsv,
    Vaapi,
    VideoToolbox,
}

/// A backend together with the encoders that succeeded on the host GPU.
///
/// Encoder support is hardware- and driver-dependent (notably HEVC and AV1),
/// so a successful H.264 smoke test must not imply that every compiled FFmpeg
/// encoder is usable.  Keeping the result of individual self-tests lets the
/// request path fall back to software for unsupported target codecs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareAccelerationCapabilities {
    pub backend: HardwareAcceleration,
    pub video_codecs: Vec<String>,
}

impl HardwareAccelerationCapabilities {
    pub fn supports_video_codec(&self, codec: &str) -> bool {
        self.video_codecs.iter().any(|candidate| candidate == codec)
    }
}

impl HardwareAcceleration {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Qsv => "qsv",
            Self::Vaapi => "vaapi",
            Self::VideoToolbox => "videotoolbox",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "nvenc" => Some(Self::Nvenc),
            "qsv" => Some(Self::Qsv),
            "vaapi" => Some(Self::Vaapi),
            "videotoolbox" => Some(Self::VideoToolbox),
            _ => None,
        }
    }

    pub fn encoder_for(self, codec: &str) -> Option<&'static str> {
        match (self, codec) {
            (Self::Nvenc, "h264") => Some("h264_nvenc"),
            (Self::Nvenc, "hevc") => Some("hevc_nvenc"),
            (Self::Nvenc, "av1") => Some("av1_nvenc"),
            (Self::Qsv, "h264") => Some("h264_qsv"),
            (Self::Qsv, "hevc") => Some("hevc_qsv"),
            (Self::Qsv, "av1") => Some("av1_qsv"),
            (Self::Vaapi, "h264") => Some("h264_vaapi"),
            (Self::Vaapi, "hevc") => Some("hevc_vaapi"),
            (Self::Vaapi, "av1") => Some("av1_vaapi"),
            (Self::VideoToolbox, "h264") => Some("h264_videotoolbox"),
            (Self::VideoToolbox, "hevc") => Some("hevc_videotoolbox"),
            _ => None,
        }
    }

    /// Codecs for which the backend has a commonly available hardware decoder.
    /// Unknown source codecs deliberately take the hardware-encoder-only path;
    /// that is slower, but never asks FFmpeg to initialise an invalid decoder.
    pub fn can_decode(self, codec: &str) -> bool {
        match self {
            Self::Nvenc => matches!(
                codec,
                "h264" | "hevc" | "mpeg2video" | "vc1" | "vp8" | "vp9" | "av1"
            ),
            Self::Qsv | Self::Vaapi => {
                matches!(
                    codec,
                    "h264" | "hevc" | "mpeg2video" | "vc1" | "vp8" | "vp9" | "av1"
                )
            }
            Self::VideoToolbox => matches!(codec, "h264" | "hevc" | "mpeg2video" | "vp9" | "av1"),
        }
    }
}

/// Probe each supported accelerator once with an actual one-frame encode.
/// Merely listing an FFmpeg encoder is insufficient: a container may include
/// the binary but lack `/dev/dri`, an NVIDIA runtime, or a matching driver.
pub async fn detect_hardware_acceleration(
    ffmpeg_path: &Path,
    preference: &str,
) -> Option<HardwareAccelerationCapabilities> {
    let preference = emby_core::config::normalize_hardware_acceleration(preference);
    if preference == "none" {
        return None;
    }

    let candidates: &[HardwareAcceleration] = if cfg!(target_os = "macos") {
        &[HardwareAcceleration::VideoToolbox]
    } else {
        // Prefer the discrete NVIDIA path when it is available. Intel QSV is
        // next, then VAAPI which covers Intel and AMD on Linux.
        &[
            HardwareAcceleration::Nvenc,
            HardwareAcceleration::Qsv,
            HardwareAcceleration::Vaapi,
        ]
    };

    for backend in candidates {
        if preference != "auto" && preference != backend.as_str() {
            continue;
        }
        if matches!(
            backend,
            HardwareAcceleration::Vaapi | HardwareAcceleration::Qsv
        ) && !Path::new("/dev/dri/renderD128").exists()
        {
            continue;
        }
        let mut video_codecs = Vec::new();
        for codec in ["h264", "hevc", "av1"] {
            if backend.encoder_for(codec).is_some()
                && hardware_encode_self_test(ffmpeg_path, *backend, codec).await
            {
                video_codecs.push(codec.to_owned());
            }
        }
        if !video_codecs.is_empty() {
            return Some(HardwareAccelerationCapabilities {
                backend: *backend,
                video_codecs,
            });
        }
    }
    None
}

async fn hardware_encode_self_test(
    ffmpeg_path: &Path,
    backend: HardwareAcceleration,
    codec: &str,
) -> bool {
    let Some(encoder) = backend.encoder_for(codec) else {
        return false;
    };
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:r=1",
        "-frames:v",
        "1",
    ];
    match backend {
        HardwareAcceleration::Nvenc => args.extend(["-c:v", encoder]),
        HardwareAcceleration::Vaapi => args.extend([
            "-vaapi_device",
            "/dev/dri/renderD128",
            "-vf",
            "format=nv12,hwupload,scale_vaapi=format=nv12",
            "-c:v",
            encoder,
        ]),
        HardwareAcceleration::Qsv => args.extend([
            "-qsv_device",
            "/dev/dri/renderD128",
            "-vf",
            "format=nv12,hwupload=extra_hw_frames=16",
            "-c:v",
            encoder,
        ]),
        HardwareAcceleration::VideoToolbox => args.extend(["-c:v", encoder]),
    }
    args.extend(["-f", "null", "-"]);

    let mut command = tokio::process::Command::new(ffmpeg_path);
    force_direct_media_network(command.args(args).kill_on_drop(true));
    match tokio::time::timeout(Duration::from_secs(8), command.output()).await {
        Ok(Ok(output)) if output.status.success() => true,
        Ok(Ok(output)) => {
            debug!(
                backend = backend.as_str(),
                codec,
                stderr = %String::from_utf8_lossy(&output.stderr),
                "Hardware acceleration self-test unavailable"
            );
            false
        }
        Ok(Err(error)) => {
            debug!(
                backend = backend.as_str(),
                codec,
                %error,
                "Cannot start hardware acceleration self-test"
            );
            false
        }
        Err(_) => {
            debug!(
                backend = backend.as_str(),
                codec, "Hardware acceleration self-test timed out"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_backends_only_expose_known_encoders() {
        assert_eq!(
            HardwareAcceleration::Vaapi.encoder_for("h264"),
            Some("h264_vaapi")
        );
        assert_eq!(
            HardwareAcceleration::Nvenc.encoder_for("av1"),
            Some("av1_nvenc")
        );
        assert_eq!(HardwareAcceleration::Qsv.encoder_for("vp9"), None);
        assert_eq!(
            HardwareAcceleration::parse("VAAPI"),
            Some(HardwareAcceleration::Vaapi)
        );
    }

    #[test]
    fn capabilities_keep_codec_support_host_specific() {
        let capabilities = HardwareAccelerationCapabilities {
            backend: HardwareAcceleration::Qsv,
            video_codecs: vec!["h264".into()],
        };
        assert!(capabilities.supports_video_codec("h264"));
        assert!(!capabilities.supports_video_codec("hevc"));
    }
}
