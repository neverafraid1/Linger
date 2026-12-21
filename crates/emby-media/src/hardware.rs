//! Hardware acceleration primitives shared by startup detection and FFmpeg
//! command construction.

/// A hardware backend which has completed Linger's startup self-test.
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
