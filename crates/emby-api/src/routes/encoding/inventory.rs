use super::*;

pub(super) async fn get_video_codec_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let codecs = video_codec_info(&state).await;
    Ok(Json(Value::Array(codecs.to_vec())))
}

pub(super) async fn get_default_codec_config(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    // Linlang currently has no independently configured hardware codec defaults.
    // Returning an empty configuration is more accurate than claiming a generic
    // H.264 default that the transcoder does not actually apply.
    Ok(Json(json!([])))
}

pub(super) async fn video_codec_info(state: &ApiState) -> &[Value] {
    // Use `get_or_try_init` so a transient FFmpeg probe failure logs a warning
    // without permanently poisoning the OnceCell cache with an empty list.
    match state
        .video_codec_info
        .get_or_try_init(|| async {
            let ffmpeg_path = &state.config.ffmpeg_path;
            let mut command = media_command(ffmpeg_path);
            command.args(["-hide_banner", "-encoders"]);
            let output = command.output().await.map_err(|error| {
                format!(
                    "Cannot execute FFmpeg at '{}' to list encoders: {error}",
                    ffmpeg_path.display()
                )
            })?;
            if !output.status.success() {
                return Err(format!(
                    "FFmpeg encoder probe at '{}' exited with {}",
                    ffmpeg_path.display(),
                    output.status
                ));
            }
            Ok::<Vec<Value>, String>(video_codec_info_from_encoder_listing(
                &String::from_utf8_lossy(&output.stdout),
            ))
        })
        .await
    {
        Ok(codecs) => codecs.as_slice(),
        Err(error) => {
            tracing::warn!(%error, "FFmpeg video codec inventory probe failed");
            &[]
        }
    }
}

pub(super) fn video_codec_info_from_encoder_listing(available: &str) -> Vec<Value> {
    [
        ("libx264", x264_codec_info as fn() -> Value),
        ("libx265", x265_codec_info as fn() -> Value),
        ("mpeg4", mpeg4_codec_info as fn() -> Value),
        ("msmpeg4", msmpeg4_codec_info as fn() -> Value),
        ("libvpx", libvpx_codec_info as fn() -> Value),
    ]
    .into_iter()
    .filter_map(|(encoder, build)| encoder_is_available(available, encoder).then(build))
    .collect()
}

fn software_codec_info(
    framework_codec: &str,
    media_type_name: &str,
    video_media_type: &str,
    name: &str,
    supports_parameters: bool,
) -> Value {
    json!({
        "CodecDeviceInfo": software_codec_device(),
        "CodecKind": "Video",
        "CommandGenerator": {},
        "CompatibleDecoderFrameworks": [],
        "DefaultPriority": 0,
        "Direction": "Encoder",
        "FrameworkCodec": framework_codec,
        "Id": format!("V-E-{framework_codec}"),
        "IsEnabledByDefault": false,
        "IsHardwareCodec": false,
        "MediaTypeName": media_type_name,
        "Name": name,
        "ProfileAndLevelInformation": [],
        "ProfilesWithLevel": [],
        "SecondaryFramework": "None",
        "SupportedColorFormatStrings": [],
        "SupportedColorFormats": [],
        "SupportedLevels": [],
        "SupportedProfiles": [],
        "SupportsParameters": supports_parameters,
        "VideoMediaType": video_media_type,
    })
}

const X264_COLOR_FORMATS: &[&str] = &[
    "yuv420p",
    "yuvj420p",
    "yuv422p",
    "yuvj422p",
    "yuv444p",
    "yuvj444p",
    "nv12",
    "nv16",
    "nv21",
    "yuv420p10",
    "yuv422p10",
    "yuv444p10",
    "nv20",
    "gray",
    "gray10",
];
const X265_COLOR_FORMATS: &[&str] = &[
    "yuv420p",
    "yuvj420p",
    "yuv422p",
    "yuvj422p",
    "yuv444p",
    "yuvj444p",
    "gbrp",
    "yuv420p10",
    "yuv422p10",
    "yuv444p10",
    "gbrp10",
    "yuv420p12",
    "yuv422p12",
    "yuv444p12",
    "gbrp12",
    "gray",
    "gray10",
    "gray12",
];

fn set_color_formats(codec: &mut Value, formats: &[&str]) {
    codec["SupportedColorFormats"] = json!(formats);
    codec["SupportedColorFormatStrings"] = Value::Array(
        formats
            .iter()
            .map(|&format| match format {
                "gray" => Value::String("GRAY8".into()),
                _ => Value::String(format.to_ascii_uppercase()),
            })
            .collect(),
    );
}

fn x264_codec_info() -> Value {
    let mut codec = software_codec_info("libx264", "H.264 (AVC)", "h264", "x264", true);
    let level = avc_level();
    let profiles = AVC_PROFILES;
    codec["MaxBitRate"] = json!("781 Mbit/s");
    codec["MinConstantRateFactor"] = json!(MIN_CRF);
    codec["MaxConstantRateFactor"] = json!(MAX_CRF);
    set_color_formats(&mut codec, X264_COLOR_FORMATS);
    codec["SupportedPresets"] = json!([
        "superfast",
        "veryfast",
        "faster",
        "fast",
        "medium",
        "slow",
        "slower",
        "veryslow"
    ]);
    codec["SupportedProfiles"] = json!(profiles);
    codec["SupportedLevels"] = json!([
        "AvcLevel1b",
        "AvcLevel1",
        "AvcLevel11",
        "AvcLevel12",
        "AvcLevel13",
        "AvcLevel2",
        "AvcLevel21",
        "AvcLevel22",
        "AvcLevel3",
        "AvcLevel31",
        "AvcLevel32",
        "AvcLevel4",
        "AvcLevel41",
        "AvcLevel42",
        "AvcLevel5",
        "AvcLevel51",
        "AvcLevel52",
        "AvcLevel6",
        "AvcLevel61",
        "AvcLevel62"
    ]);
    codec["ProfileAndLevelInformation"] = Value::Array(
        profiles
            .iter()
            .map(|profile| json!({"Level": level.clone(), "Profile": avc_profile(profile)}))
            .collect(),
    );
    codec["ProfilesWithLevel"] = json!(
        profiles
            .iter()
            .map(|profile| json!({"Level": "AvcLevel62", "Profile": profile}))
            .collect::<Vec<_>>()
    );
    codec
}

fn x265_codec_info() -> Value {
    let mut codec = software_codec_info("libx265", "H.265 (HEVC)", "hevc", "x265", true);
    let level = hevc_level();
    let profiles = ["HevcProfileMain", "HevcProfileMain10"];
    codec["MaxBitRate"] = json!("234 Mbit/s");
    codec["MinConstantRateFactor"] = json!(MIN_CRF);
    codec["MaxConstantRateFactor"] = json!(MAX_CRF);
    set_color_formats(&mut codec, X265_COLOR_FORMATS);
    codec["SupportedPresets"] = json!(X265_PRESETS);
    codec["SupportedProfiles"] = json!(profiles);
    codec["SupportedLevels"] = json!([
        "HevcLevel1",
        "HevcLevel2",
        "HevcLevel21",
        "HevcLevel3",
        "HevcLevel31",
        "HevcLevel4",
        "HevcLevel41",
        "HevcLevel5",
        "HevcLevel51",
        "HevcLevel52",
        "HevcLevel6",
        "HevcLevel61",
        "HevcLevel62"
    ]);
    codec["ProfileAndLevelInformation"] = Value::Array(
        profiles
            .iter()
            .map(|profile| json!({"Level": level.clone(), "Profile": hevc_profile(profile)}))
            .collect(),
    );
    codec["ProfilesWithLevel"] = json!(
        profiles
            .iter()
            .map(|profile| json!({"Level": "HevcLevel62", "Profile": profile}))
            .collect::<Vec<_>>()
    );
    codec
}

fn mpeg4_codec_info() -> Value {
    software_codec_info("mpeg4", "MPEG-4", "mpeg4", "MPEG-4 part 2", false)
}

fn msmpeg4_codec_info() -> Value {
    software_codec_info(
        "msmpeg4",
        "MPEG-4 part 2 Microsoft variant version 3",
        "msmpeg4v3",
        "MPEG-4 part 2 (MS Variant 3)",
        false,
    )
}

fn libvpx_codec_info() -> Value {
    let mut codec = software_codec_info("libvpx", "VP8", "vp8", "libvpx VP8", false);
    let level = json!({
        "Description": "Default Level",
        "Id": "Vp8Levels.Vp8levelDefault",
        "Ordinal": 0,
        "ResolutionRateStrings": [],
        "ResolutionRates": [],
        "ResolutionRatesDisplay": "",
        "ShortName": "Vp8levelDefault"
    });
    let profile = json!({
        "BitDepths": [8],
        "Description": "Profile 0",
        "Details": "For non-zero values the encoder increasingly optimizes for reduced complexity playback on low powered devices at the expense of encode quality. For example using 1 tells the encoder only to use only bi-linear sub pixel filtering and a simplified loop filter. In general most users will want to set a value of 0 or ignore this parameter unless they are encoding high resolution content and require playback on very low power devices.",
        "Id": "Vp8Profiles.Vp8Profile0",
        "ShortName": "Vp8Profile0"
    });
    codec["MinConstantRateFactor"] = json!(4);
    codec["MaxConstantRateFactor"] = json!(63);
    codec["SupportedProfiles"] = json!(["Vp8Profile0"]);
    codec["SupportedLevels"] = json!(["Vp8levelDefault"]);
    codec["ProfileAndLevelInformation"] = json!([{"Level": level, "Profile": profile}]);
    codec["ProfilesWithLevel"] = json!([{"Level": "Vp8levelDefault", "Profile": "Vp8Profile0"}]);
    codec
}

fn avc_level() -> Value {
    json!({
        "Description": "Level 6.2",
        "Id": "AvcLevels.AvcLevel62",
        "MaxBitRate": "781 Mbit/s",
        "MaxBitRateDisplay": "781 Mbit/s",
        "Ordinal": 62,
        "ResolutionRateStrings": ["8192x4320@120", "7680x4320@129", "3840x2160@300"],
        "ResolutionRates": ["8192x4320@120", "7680x4320@129", "3840x2160@300"],
        "ResolutionRatesDisplay": "8192x4320@120, 7680x4320@129, 3840x2160@300",
        "ShortName": "AvcLevel62"
    })
}

fn avc_profile(profile: &str) -> Value {
    match profile {
        "AvcProfileBaseline" => json!({
            "BitDepths": [8],
            "Description": "Baseline Profile",
            "Details": "Primarily for low-cost applications that require additional data loss robustness, this profile is used in some videoconferencing and mobile applications. This profile includes all features that are supported in the Constrained Baseline Profile, plus three additional features that can be used for loss robustness (or for other purposes such as low-delay multi-point video stream compositing). The importance of this profile has faded somewhat since the definition of the Constrained Baseline Profile in 2009. All Constrained Baseline Profile bitstreams are also considered to be Baseline Profile bitstreams, as these two profiles share the same profile identifier code value.",
            "Id": "AvcProfiles.AvcProfileBaseline",
            "ShortName": "AvcProfileBaseline"
        }),
        "AvcProfileMain" => json!({
            "BitDepths": [8],
            "Description": "Main Profile",
            "Details": "This profile is used for standard-definition digital TV broadcasts that use the MPEG-4 format as defined in the DVB standard. It is not, however, used for high-definition television broadcasts, as the importance of this profile faded when the High Profile was developed in 2004 for that application.",
            "Id": "AvcProfiles.AvcProfileMain",
            "ShortName": "AvcProfileMain"
        }),
        "AvcProfileHigh" => json!({
            "BitDepths": [8],
            "Description": "High Profile",
            "Details": "The primary profile for broadcast and disc storage applications, particularly for high-definition television applications (for example, this is the profile adopted by the Blu-ray Disc storage format and the DVB HDTV broadcast service).",
            "Id": "AvcProfiles.AvcProfileHigh",
            "ShortName": "AvcProfileHigh"
        }),
        "AvcProfileHigh10" => json!({
            "BitDepths": [10],
            "Description": "High 10 Profile",
            "Details": "Going beyond typical mainstream consumer product capabilities, this profile builds on top of the High Profile, adding support for up to 10 bits per sample of decoded picture precision.",
            "Id": "AvcProfiles.AvcProfileHigh10",
            "ShortName": "AvcProfileHigh10"
        }),
        "AvcProfileHigh422" => json!({
            "BitDepths": [10],
            "Description": "High 4:2:2 Profile",
            "Details": "Primarily targeting professional applications that use interlaced video, this profile builds on top of the High 10 Profile, adding support for the 4:2:2 chroma subsampling format while using up to 10 bits per sample of decoded picture precision.",
            "Id": "AvcProfiles.AvcProfileHigh422",
            "ShortName": "AvcProfileHigh422"
        }),
        "AvcProfileHigh444" => json!({
            "BitDepths": [10, 12, 14],
            "Description": "High 4:4:4 Predictive Profile",
            "Details": "This profile builds on top of the High 4:2:2 Profile, supporting up to 4:4:4 chroma sampling, up to 14 bits per sample, and additionally supporting efficient lossless region coding and the coding of each picture as three separate color planes.",
            "Id": "AvcProfiles.AvcProfileHigh444",
            "ShortName": "AvcProfileHigh444"
        }),
        _ => unreachable!("unsupported AVC profile"),
    }
}

fn hevc_level() -> Value {
    json!({
        "Description": "Level 6.2",
        "Id": "HevcLevels.HevcLevel62",
        "MaxBitRate": "234 Mbit/s",
        "MaxBitRateDisplay": "234 Mbit/s",
        "Ordinal": 62,
        "ResolutionRateStrings": ["8192x8192@60", "8192x4320@120", "7680x4320@128", "3840x2160@300"],
        "ResolutionRates": ["8192x8192@60", "8192x4320@120", "7680x4320@128", "3840x2160@300"],
        "ResolutionRatesDisplay": "8192x8192@60, 8192x4320@120, 7680x4320@128, 3840x2160@300",
        "ShortName": "HevcLevel62"
    })
}

fn hevc_profile(profile: &str) -> Value {
    match profile {
        "HevcProfileMain" => json!({
            "BitDepths": [8],
            "Description": "Main Profile",
            "Details": "The Main profile allows for a bit depth of 8-bits per sample with 4:2:0 chroma sampling, which is the most common type of video used with consumer devices.",
            "Id": "HevcProfiles.HevcProfileMain",
            "ShortName": "HevcProfileMain"
        }),
        "HevcProfileMain10" => json!({
            "BitDepths": [8, 10],
            "Description": "Main 10 Profile",
            "Details": "The Main 10 profile allows for a bit depth of 8-bits to 10-bits per sample with 4:2:0 chroma sampling. allows for improved video quality since it can support video with a higher bit depth than what is supported by the Main profile.[140] Additionally, in the Main 10 profile 8-bit video can be coded with a higher bit depth of 10-bits, which allows improved coding efficiency compared to the Main profile.",
            "Id": "HevcProfiles.HevcProfileMain10",
            "ShortName": "HevcProfileMain10"
        }),
        _ => unreachable!("unsupported HEVC profile"),
    }
}

fn encoder_is_available(encoders: &str, name: &str) -> bool {
    encoders.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(parts.next(), Some(flags) if flags.starts_with('V')) && parts.next() == Some(name)
    })
}

fn software_codec_device() -> Value {
    json!({
        "Capabilities": {
            "SupportsHwUpload": false,
            "SupportsHwDownload": false,
            "SupportsStandaloneDeviceInit": false,
            "Supports10BitProcessing": false,
            "SupportsNativeToneMapping": false
        },
        "Adapter": 0,
        "Name": "Software Codec",
        "Desription": "Software Codec",
        "DeviceId": 0,
        "HardwareContextFramework": "None",
        "VendorId": 0
    })
}
