//! Trakt API v2 `/sync/collection` technical media metadata extraction.

use serde_json::{Value, json};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraktCollectionMediaSpecs {
    pub resolution: Option<&'static str>,
    pub hdr: Option<&'static str>,
    pub audio: Option<&'static str>,
    pub audio_channels: Option<&'static str>,
}

impl TraktCollectionMediaSpecs {
    pub fn is_empty(&self) -> bool {
        self.resolution.is_none()
            && self.hdr.is_none()
            && self.audio.is_none()
            && self.audio_channels.is_none()
    }

    /// Attaches `"media_type": "digital"` and all non-null technical metadata
    /// fields onto a Trakt Collection movie JSON object when at least one
    /// technical property was detected.
    pub fn apply_to_trakt_object(&self, entry: &mut Value) {
        if self.is_empty() {
            return;
        }
        let Some(obj) = entry.as_object_mut() else {
            return;
        };
        obj.insert("media_type".into(), json!("digital"));
        if let Some(resolution) = self.resolution {
            obj.insert("resolution".into(), json!(resolution));
        }
        if let Some(hdr) = self.hdr {
            obj.insert("hdr".into(), json!(hdr));
        }
        if let Some(audio) = self.audio {
            obj.insert("audio".into(), json!(audio));
        }
        if let Some(channels) = self.audio_channels {
            obj.insert("audio_channels".into(), json!(channels));
        }
    }
}

/// Extracts Trakt Collection v2 technical metadata (`resolution`, `hdr`,
/// `audio`, `audio_channels`) from Linlang's `media_versions.media_streams`
/// JSON array, falling back to `fallback_width` / `fallback_height` when video
/// stream dimensions are omitted.
pub fn extract_trakt_media_specs(
    media_streams: &Value,
    fallback_width: Option<i32>,
    fallback_height: Option<i32>,
) -> TraktCollectionMediaSpecs {
    let streams = media_streams.as_array();
    let video_stream = streams.and_then(|arr| {
        arr.iter()
            .find(|s| field_str(s, "Type").is_some_and(|t| t.eq_ignore_ascii_case("Video")))
    });
    let audio_stream = streams.and_then(|arr| select_primary_audio_stream(arr));

    let width = video_stream
        .and_then(|v| field_i32(v, "Width"))
        .or(fallback_width)
        .unwrap_or(0);
    let height = video_stream
        .and_then(|v| field_i32(v, "Height"))
        .or(fallback_height)
        .unwrap_or(0);
    let interlaced = video_stream
        .and_then(|v| field_bool(v, "IsInterlaced"))
        .unwrap_or(false);

    let resolution = map_resolution(width, height, interlaced);
    let hdr = video_stream.and_then(extract_hdr);
    let audio = audio_stream.and_then(extract_audio_codec);
    let audio_channels = audio_stream.and_then(extract_audio_channels);

    TraktCollectionMediaSpecs {
        resolution,
        hdr,
        audio,
        audio_channels,
    }
}

fn select_primary_audio_stream(streams: &[Value]) -> Option<&Value> {
    let mut first_audio = None;
    for stream in streams {
        if !field_str(stream, "Type").is_some_and(|t| t.eq_ignore_ascii_case("Audio")) {
            continue;
        }
        if field_bool(stream, "IsDefault") == Some(true) {
            return Some(stream);
        }
        if first_audio.is_none() {
            first_audio = Some(stream);
        }
    }
    first_audio
}

fn map_resolution(w: i32, h: i32, interlaced: bool) -> Option<&'static str> {
    if w >= 3200 || h >= 1800 {
        Some("uhd_4k")
    } else if w >= 1800 || h >= 1000 {
        Some(if interlaced { "hd_1080i" } else { "hd_1080p" })
    } else if w >= 1200 || h >= 700 {
        Some("hd_720p")
    } else if h >= 540 {
        Some(if interlaced { "sd_576i" } else { "sd_576p" })
    } else if w > 0 || h > 0 {
        Some(if interlaced { "sd_480i" } else { "sd_480p" })
    } else {
        None
    }
}

fn extract_hdr(video: &Value) -> Option<&'static str> {
    let fields: Vec<String> = ["ExtendedVideoType", "VideoRangeType", "ColorTransfer"]
        .into_iter()
        .filter_map(|key| field_str(video, key))
        .map(|val| val.trim().to_ascii_lowercase())
        .filter(|val| !val.is_empty())
        .collect();
    if fields.is_empty() {
        return None;
    }
    if fields.iter().any(|v| {
        v.contains("dolbyvision")
            || v.contains("dolby vision")
            || v.starts_with("dovi")
            || v.contains("dovi")
    }) {
        return Some("dolby_vision");
    }
    if fields
        .iter()
        .any(|v| v.contains("hdr10plus") || v.contains("hdr10+"))
    {
        return Some("hdr10_plus");
    }
    if fields
        .iter()
        .any(|v| v.contains("hdr10") || v.contains("smpte2084") || v.contains("pq"))
    {
        return Some("hdr10");
    }
    if fields
        .iter()
        .any(|v| v.contains("hyperloggamma") || v.contains("hlg") || v.contains("arib-std-b67"))
    {
        return Some("hlg");
    }
    None
}

fn extract_audio_codec(audio: &Value) -> Option<&'static str> {
    let codec = field_str(audio, "Codec")?.trim().to_ascii_lowercase();
    if codec.is_empty() {
        return None;
    }
    let meta = ["Profile", "DisplayTitle", "Title"]
        .into_iter()
        .filter_map(|k| field_str(audio, k))
        .map(|s| s.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");

    match codec.as_str() {
        "truehd" => Some(if meta.contains("atmos") {
            "dolby_atmos"
        } else {
            "dolby_truehd"
        }),
        "eac3" => Some(if meta.contains("atmos") {
            "dolby_digital_plus_atmos"
        } else {
            "dolby_digital_plus"
        }),
        "ac3" => Some("dolby_digital"),
        "dts" | "dca" => Some(map_dts_variant(&meta)),
        "flac" => Some("flac"),
        "aac" => Some("aac"),
        "opus" => Some("ogg_opus"),
        "vorbis" => Some("ogg"),
        "mp3" => Some("mp3"),
        c if c.starts_with("pcm_") || c.starts_with("lpcm") => Some("lpcm"),
        c if c.starts_with("wma") => Some("wma"),
        _ => None,
    }
}

fn map_dts_variant(meta: &str) -> &'static str {
    if meta.contains("dts:x") || meta.contains("dts-x") || meta.contains("dtsx") {
        "dts_x"
    } else if meta.contains("dts-hd ma") || meta.contains("master audio") || has_word(meta, "ma") {
        "dts_ma"
    } else if meta.contains("dts-hd hra")
        || meta.contains("high resolution")
        || has_word(meta, "hra")
    {
        "dts_hr"
    } else {
        "dts"
    }
}

fn has_word(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token == needle)
}

fn extract_audio_channels(audio: &Value) -> Option<&'static str> {
    let raw_layout = field_str(audio, "ChannelLayout")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let base_layout = raw_layout
        .split('(')
        .next()
        .map(str::trim)
        .unwrap_or_default();

    let from_layout = match base_layout {
        "mono" | "1.0" => Some("1.0"),
        "stereo" | "2.0" => Some("2.0"),
        "2.1" => Some("2.1"),
        "3.0" => Some("3.0"),
        "3.1" => Some("3.1"),
        "4.0" | "quad" => Some("4.0"),
        "4.1" => Some("4.1"),
        "5.0" => Some("5.0"),
        "5.1" => Some("5.1"),
        "6.1" => Some("6.1"),
        "7.1" => Some("7.1"),
        "9.1" | "7.1.2" => Some("9.1"),
        "10.1" => Some("10.1"),
        _ => None,
    };
    if from_layout.is_some() {
        return from_layout;
    }

    let has_lfe = raw_layout.contains("lfe") || raw_layout.contains("2.1");
    match field_i32(audio, "Channels") {
        Some(1) => Some("1.0"),
        Some(2) => Some("2.0"),
        Some(3) => Some(if has_lfe { "2.1" } else { "3.0" }),
        Some(4) => Some("4.0"),
        Some(5) => Some("5.0"),
        Some(6) => Some("5.1"),
        Some(7) => Some("6.1"),
        Some(8) => Some("7.1"),
        Some(10) => Some("9.1"),
        Some(11) => Some("10.1"),
        _ => None,
    }
}

fn field_val<'a>(obj: &'a Value, key: &str) -> Option<&'a Value> {
    let map = obj.as_object()?;
    map.get(key).or_else(|| {
        map.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    })
}

fn field_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    field_val(obj, key)?.as_str()
}

fn field_i32(obj: &Value, key: &str) -> Option<i32> {
    let val = field_val(obj, key)?;
    val.as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .or_else(|| val.as_str()?.trim().parse::<i32>().ok())
}

fn field_bool(obj: &Value, key: &str) -> Option<bool> {
    field_val(obj, key)?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_cropped_1080p_and_uhd_dovi_atmos_7_1_specs() {
        let cropped_1080p = json!([
            {
                "Type": "Video",
                "Codec": "h264",
                "Width": 1920,
                "Height": 800,
                "ColorTransfer": "bt709"
            },
            {
                "Type": "Audio",
                "Codec": "aac",
                "Channels": 2,
                "ChannelLayout": "stereo",
                "IsDefault": true
            }
        ]);
        let specs_1080 = extract_trakt_media_specs(&cropped_1080p, None, None);
        assert_eq!(
            specs_1080,
            TraktCollectionMediaSpecs {
                resolution: Some("hd_1080p"),
                hdr: None,
                audio: Some("aac"),
                audio_channels: Some("2.0"),
            }
        );

        let uhd_dovi_atmos = json!([
            {
                "Type": "Video",
                "Codec": "hevc",
                "Width": 3840,
                "Height": 1600,
                "ExtendedVideoType": "DolbyVision",
                "VideoRangeType": "DOVIWithHDR10",
                "ColorTransfer": "smpte2084"
            },
            {
                "Type": "Audio",
                "Codec": "ac3",
                "Channels": 2,
                "IsDefault": false,
                "Title": "Commentary"
            },
            {
                "Type": "Audio",
                "Codec": "truehd",
                "Profile": "Dolby TrueHD + Dolby Atmos",
                "Channels": 8,
                "ChannelLayout": "7.1",
                "IsDefault": true
            }
        ]);
        let specs_4k = extract_trakt_media_specs(&uhd_dovi_atmos, None, None);
        assert_eq!(
            specs_4k,
            TraktCollectionMediaSpecs {
                resolution: Some("uhd_4k"),
                hdr: Some("dolby_vision"),
                audio: Some("dolby_atmos"),
                audio_channels: Some("7.1"),
            }
        );

        let mut payload = json!({
            "ids": { "tmdb": 438631 },
            "title": "Dune",
            "year": 2021
        });
        specs_4k.apply_to_trakt_object(&mut payload);
        assert_eq!(payload["media_type"], "digital");
        assert_eq!(payload["resolution"], "uhd_4k");
        assert_eq!(payload["hdr"], "dolby_vision");
        assert_eq!(payload["audio"], "dolby_atmos");
        assert_eq!(payload["audio_channels"], "7.1");
    }

    #[test]
    fn covers_hdr_variants_dts_word_boundaries_interlaced_and_empty_fallbacks() {
        let hdr10p_dts_ma = json!([
            {
                "Type": "Video",
                "Width": 1920,
                "Height": 1080,
                "IsInterlaced": true,
                "VideoRangeType": "HDR10+"
            },
            {
                "Type": "Audio",
                "Codec": "dts",
                "Profile": "DTS-HD MA",
                "Channels": 6,
                "ChannelLayout": "5.1(side)"
            }
        ]);
        let specs = extract_trakt_media_specs(&hdr10p_dts_ma, None, None);
        assert_eq!(specs.resolution, Some("hd_1080i"));
        assert_eq!(specs.hdr, Some("hdr10_plus"));
        assert_eq!(specs.audio, Some("dts_ma"));
        assert_eq!(specs.audio_channels, Some("5.1"));

        // "Mandarin" title on plain DTS must NOT trigger "ma" substring false positive.
        let mandarin_dts = json!([
            {
                "Type": "Video",
                "Width": 1280,
                "Height": 720,
                "ColorTransfer": "arib-std-b67"
            },
            {
                "Type": "Audio",
                "Codec": "dts",
                "Title": "Mandarin Main Track",
                "Channels": 3,
                "ChannelLayout": "FL+FR+LFE"
            }
        ]);
        let specs2 = extract_trakt_media_specs(&mandarin_dts, None, None);
        assert_eq!(specs2.resolution, Some("hd_720p"));
        assert_eq!(specs2.hdr, Some("hlg"));
        assert_eq!(specs2.audio, Some("dts"));
        assert_eq!(specs2.audio_channels, Some("2.1"));

        // Fallback dimensions without streams still attach resolution; completely empty stays clean.
        let fallback_only = extract_trakt_media_specs(&json!([]), Some(720), Some(576));
        assert_eq!(fallback_only.resolution, Some("sd_576p"));
        let empty = extract_trakt_media_specs(&json!([]), None, None);
        assert!(empty.is_empty());
        let mut untouched = json!({ "ids": { "tmdb": 1 } });
        empty.apply_to_trakt_object(&mut untouched);
        assert!(untouched.get("media_type").is_none());
    }
}
