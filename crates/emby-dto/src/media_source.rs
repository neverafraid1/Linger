//! Media source and stream DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize, Serializer};
use serde_with::skip_serializing_none;
use std::collections::HashMap;

/// Represents a single audio, video, or subtitle stream within a media source.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaStream {
    pub index: i32,
    pub codec: Option<String>,
    pub codec_tag: Option<String>,
    pub language: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub color_space: Option<String>,
    pub color_range: Option<String>,
    pub comment: Option<String>,
    pub stream_start_time_ticks: Option<i64>,
    pub time_base: Option<String>,
    pub channel_layout: Option<String>,
    pub title: Option<String>,
    pub extradata: Option<String>,
    pub display_title: Option<String>,
    pub nal_length_size: Option<String>,
    pub is_interlaced: bool,
    #[serde(rename = "IsAVC")]
    pub is_avc: Option<bool>,
    pub bit_rate: Option<i32>,
    pub bit_depth: Option<i32>,
    pub ref_frames: Option<i32>,
    pub rotation: Option<i32>,
    pub packet_length: Option<i32>,
    pub channels: Option<i32>,
    pub sample_rate: Option<i32>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: Option<bool>,
    pub height: Option<i32>,
    pub width: Option<i32>,
    pub average_frame_rate: Option<f32>,
    pub real_frame_rate: Option<f32>,
    pub profile: Option<String>,
    #[serde(rename = "Type")]
    pub stream_type: Option<crate::enums::MediaStreamType>,
    pub aspect_ratio: Option<String>,
    pub is_external: bool,
    pub is_text_subtitle_stream: bool,
    pub supports_external_stream: bool,
    pub path: Option<String>,
    pub protocol: Option<crate::enums::MediaProtocol>,
    pub pixel_format: Option<String>,
    #[serde(serialize_with = "serialize_optional_media_level")]
    pub level: Option<f64>,
    pub is_anamorphic: Option<bool>,
    pub extended_video_type: Option<crate::enums::ExtendedVideoTypes>,
    pub extended_video_sub_type: Option<crate::enums::ExtendedVideoSubTypes>,
    pub extended_video_sub_type_description: Option<String>,
    pub video_range: Option<String>,
    pub video_range_type: Option<String>,
    pub localized_default: Option<String>,
    pub localized_forced: Option<String>,
    pub display_language: Option<String>,
    pub delivery_method: Option<crate::enums::SubtitleDeliveryMethod>,
    pub delivery_url: Option<String>,
    pub is_external_url: Option<bool>,
    pub is_chunked_response: Option<bool>,
    pub transcoding_sub_protocol: Option<String>,
    pub transcoding_container: Option<String>,
    pub item_id: Option<String>,
    pub server_id: Option<String>,
    pub attachment_size: Option<i32>,
    pub mime_type: Option<String>,
    pub subtitle_location_type: Option<crate::enums::SubtitleLocationType>,
}

/// Represents a media source (file or stream) for a library item.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaSourceInfo {
    pub item_id: Option<String>,
    pub protocol: Option<crate::enums::MediaProtocol>,
    pub id: Option<String>,
    pub path: Option<String>,
    pub encoder_path: Option<String>,
    pub encoder_protocol: Option<crate::enums::MediaProtocol>,
    #[serde(rename = "Type")]
    pub source_type: Option<crate::enums::MediaSourceType>,
    pub probe_path: Option<String>,
    pub probe_protocol: Option<crate::enums::MediaProtocol>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub name: Option<String>,
    pub sort_name: Option<String>,
    pub is_remote: bool,
    #[serde(rename = "ETag")]
    pub etag: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub container_start_time_ticks: Option<i64>,
    pub trancode_live_start_index: Option<i32>,
    pub wall_clock_start: Option<chrono::DateTime<chrono::Utc>>,
    pub read_at_native_framerate: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignore_dts: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignore_index: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gen_pts_input: bool,
    pub supports_transcoding: bool,
    pub supports_direct_stream: bool,
    pub supports_direct_play: bool,
    pub is_infinite_stream: bool,
    pub requires_opening: bool,
    pub open_token: Option<String>,
    pub requires_closing: bool,
    pub live_stream_id: Option<String>,
    pub buffer_ms: Option<i32>,
    pub requires_looping: bool,
    pub supports_probing: bool,
    pub video_type: Option<String>,
    pub iso_type: Option<String>,
    pub video3_d_format: Option<crate::enums::Video3DFormat>,
    pub media_streams: Vec<MediaStream>,
    pub chapters: Vec<ChapterInfo>,
    pub formats: Vec<String>,
    pub bitrate: Option<i32>,
    pub timestamp: Option<crate::enums::TransportStreamTimestamp>,
    pub required_http_headers: HashMap<String, String>,
    pub direct_stream_url: Option<String>,
    pub transcoding_url: Option<String>,
    pub transcoding_sub_protocol: Option<String>,
    pub transcoding_container: Option<String>,
    pub analyze_duration_ms: Option<i32>,
    pub default_audio_stream_index: Option<i32>,
    pub default_subtitle_stream_index: Option<i32>,
    pub add_api_key_to_direct_stream_url: Option<bool>,
    pub has_mixed_protocols: Option<bool>,
    pub server_id: Option<String>,
    pub mime_type: Option<String>,
}

/// An external URL associated with a media item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ExternalUrl {
    pub name: Option<String>,
    pub url: Option<String>,
}

/// A media URL (e.g. remote trailer).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct MediaUrl {
    pub url: Option<String>,
    pub name: Option<String>,
}

/// A simple name/string-id pair.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct NameIdPair {
    pub name: Option<String>,
    pub id: Option<String>,
}

/// A simple name/int64-id pair.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct NameLongIdPair {
    pub name: Option<String>,
    pub id: Option<i64>,
}

/// Represents a chapter marker within a media item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ChapterInfo {
    pub start_position_ticks: i64,
    pub name: Option<String>,
    pub image_tag: Option<String>,
    pub marker_type: Option<crate::enums::MarkerType>,
    pub chapter_index: Option<i32>,
}

fn serialize_optional_media_level<S>(level: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match level {
        Some(value)
            if value.is_finite()
                && value.fract() == 0.0
                && *value >= i64::MIN as f64
                && *value <= i64::MAX as f64 =>
        {
            serializer.serialize_i64(*value as i64)
        }
        Some(value) => serializer.serialize_f64(*value),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_whole_codec_levels_like_emby() {
        let stream = MediaStream {
            level: Some(41.0),
            ..Default::default()
        };
        assert!(
            serde_json::to_string(&stream)
                .expect("media stream serialization")
                .contains("\"Level\":41")
        );
    }

    #[test]
    fn preserves_extended_stream_and_direct_stream_fields() {
        let stream: MediaStream = serde_json::from_value(serde_json::json!({
            "Index": 2,
            "Type": "Subtitle",
            "IsHearingImpaired": true,
            "Rotation": 90,
            "SubtitleLocationType": "InternalStream"
        }))
        .unwrap();
        assert_eq!(stream.is_hearing_impaired, Some(true));
        assert_eq!(stream.rotation, Some(90));

        let source = MediaSourceInfo {
            direct_stream_url: Some("/Videos/42/stream.mkv?Static=true".into()),
            ..Default::default()
        };
        let value = serde_json::to_value(source).unwrap();
        assert_eq!(
            value["DirectStreamUrl"],
            "/Videos/42/stream.mkv?Static=true"
        );
    }
}
