//! Base item DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
use std::collections::HashMap;

use crate::media_source::{
    ChapterInfo, ExternalUrl, MediaSourceInfo, MediaStream, MediaUrl, NameIdPair, NameLongIdPair,
};

/// Type alias for provider ID dictionaries.
pub type ProviderIdDictionary = HashMap<String, String>;

/// Represents a person associated with a media item (actor, director, etc.).
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct BaseItemPerson {
    pub name: Option<String>,
    pub id: Option<String>,
    /// Persisted client-facing ID. Media metadata retains the canonical
    /// provider identity in `Id` so credits remain deduplicated internally.
    #[serde(skip_serializing)]
    pub public_id: Option<String>,
    pub role: Option<String>,
    #[serde(rename = "Type")]
    pub person_type: Option<String>,
    pub primary_image_tag: Option<String>,
}

/// The primary DTO representing any item in the Emby library.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct BaseItemDto {
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub server_id: Option<String>,
    pub id: Option<String>,
    pub guid: Option<String>,
    pub etag: Option<String>,
    pub prefix: Option<String>,
    pub tuner_name: Option<String>,
    pub source_type: Option<String>,
    pub playlist_item_id: Option<String>,
    pub date_created: Option<String>,
    pub date_modified: Option<String>,
    pub date_last_media_added: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub average_frame_rate: Option<f32>,
    pub real_frame_rate: Option<f32>,
    pub extra_type: Option<String>,
    pub sort_index_number: Option<i32>,
    pub sort_parent_index_number: Option<i32>,
    pub airs_before_season_number: Option<i32>,
    pub airs_after_season_number: Option<i32>,
    pub airs_before_episode_number: Option<i32>,
    pub can_delete: Option<bool>,
    pub can_download: Option<bool>,
    pub can_edit_items: Option<bool>,
    pub supports_resume: Option<bool>,
    pub has_subtitles: Option<bool>,
    pub preferred_metadata_language: Option<String>,
    pub preferred_metadata_country_code: Option<String>,
    pub supports_sync: Option<bool>,
    pub can_manage_access: Option<bool>,
    pub can_leave_content: Option<bool>,
    pub can_make_public: Option<bool>,
    pub container: Option<String>,
    pub mime_type: Option<String>,
    pub size: Option<i64>,
    pub bitrate: Option<i32>,
    pub file_name: Option<String>,
    pub sort_name: Option<String>,
    pub forced_sort_name: Option<String>,
    pub video3_d_format: Option<crate::enums::Video3DFormat>,
    pub premiere_date: Option<String>,
    pub external_urls: Vec<ExternalUrl>,
    pub media_sources: Vec<MediaSourceInfo>,
    pub critic_rating: Option<f32>,
    pub game_system_id: Option<i64>,
    pub as_series: Option<bool>,
    pub game_system: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub production_locations: Vec<String>,
    pub path: Option<String>,
    pub enable_media_source_display: Option<bool>,
    pub official_rating: Option<String>,
    pub custom_rating: Option<String>,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub overview: Option<String>,
    pub taglines: Vec<String>,
    pub genres: Vec<String>,
    pub community_rating: Option<f32>,
    pub cumulative_run_time_ticks: Option<i64>,
    pub run_time_ticks: Option<i64>,
    pub play_access: Option<String>,
    pub aspect_ratio: Option<String>,
    pub production_year: Option<i32>,
    pub is_place_holder: Option<bool>,
    pub number: Option<String>,
    pub channel_number: Option<String>,
    pub index_number: Option<i32>,
    pub index_number_end: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub remote_trailers: Vec<MediaUrl>,
    pub provider_ids: Option<ProviderIdDictionary>,
    #[serde(rename = "IsHD")]
    pub is_hd: Option<bool>,
    pub is_folder: Option<bool>,
    pub parent_id: Option<String>,
    #[serde(rename = "Type")]
    pub item_type: Option<String>,
    pub people: Vec<BaseItemPerson>,
    pub studios: Vec<NameLongIdPair>,
    pub genre_items: Vec<NameLongIdPair>,
    pub tag_items: Vec<NameLongIdPair>,
    pub parent_logo_url: Option<String>,
    pub parent_logo_item_id: Option<String>,
    pub parent_backdrop_item_id: Option<String>,
    pub parent_backdrop_image_tags: Vec<String>,
    pub local_trailer_count: Option<i32>,
    pub user_data: Option<serde_json::Value>,
    pub recursive_item_count: Option<i32>,
    pub child_count: Option<i32>,
    pub season_count: Option<i32>,
    pub series_name: Option<String>,
    pub series_id: Option<String>,
    pub season_id: Option<String>,
    pub special_feature_count: Option<i32>,
    pub display_preferences_id: Option<String>,
    pub presentation_unique_key: Option<String>,
    pub status: Option<String>,
    pub air_time: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub air_days: Vec<crate::enums::DayOfWeek>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub primary_image_aspect_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artist_items: Vec<NameIdPair>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub composers: Vec<NameIdPair>,
    pub album: Option<String>,
    pub collection_type: Option<String>,
    pub display_order: Option<String>,
    pub album_id: Option<String>,
    pub album_primary_image_tag: Option<String>,
    pub series_primary_image_tag: Option<String>,
    pub album_artist: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub album_artists: Vec<NameIdPair>,
    pub season_name: Option<String>,
    pub media_streams: Vec<MediaStream>,
    pub video_type: Option<String>,
    pub part_count: Option<i32>,
    pub media_source_count: Option<i32>,
    pub primary_image_item_id: Option<String>,
    pub primary_image_tag: Option<String>,
    pub image_tags: HashMap<String, String>,
    pub backdrop_image_tags: Vec<String>,
    pub screenshot_image_tags: Vec<String>,
    pub parent_logo_image_tag: Option<String>,
    pub parent_art_item_id: Option<String>,
    pub parent_art_image_tag: Option<String>,
    pub series_thumb_image_tag: Option<String>,
    pub series_studio: Option<String>,
    pub parent_thumb_item_id: Option<String>,
    pub parent_thumb_image_tag: Option<String>,
    pub parent_primary_image_item_id: Option<String>,
    pub parent_primary_image_tag: Option<String>,
    pub chapters: Vec<ChapterInfo>,
    pub location_type: Option<crate::enums::LocationType>,
    pub media_type: Option<String>,
    pub end_date: Option<String>,
    pub locked_fields: Vec<crate::enums::MetadataFields>,
    pub trailer_count: Option<i32>,
    pub movie_count: Option<i32>,
    pub series_count: Option<i32>,
    pub program_count: Option<i32>,
    pub episode_count: Option<i32>,
    pub song_count: Option<i32>,
    pub album_count: Option<i32>,
    pub artist_count: Option<i32>,
    pub music_video_count: Option<i32>,
    pub lock_data: Option<bool>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub software: Option<String>,
    pub exposure_time: Option<f64>,
    pub focal_length: Option<f64>,
    pub image_orientation: Option<crate::enums::DrawingImageOrientation>,
    pub aperture: Option<f64>,
    pub shutter_speed: Option<f64>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub altitude: Option<f64>,
    pub iso_speed_rating: Option<i32>,
    pub series_timer_id: Option<String>,
    pub program_id: Option<String>,
    pub channel_primary_image_tag: Option<String>,
    pub start_date: Option<String>,
    pub completion_percentage: Option<f64>,
    pub is_repeat: Option<bool>,
    pub is_new: Option<bool>,
    pub episode_title: Option<String>,
    pub channel_type: Option<String>,
    pub audio: Option<String>,
    pub is_movie: Option<bool>,
    pub is_sports: Option<bool>,
    pub is_series: Option<bool>,
    pub is_live: Option<bool>,
    pub is_news: Option<bool>,
    pub is_kids: Option<bool>,
    pub is_premiere: Option<bool>,
    pub disabled: Option<bool>,
    pub management_id: Option<String>,
    pub timer_id: Option<String>,
    pub subviews: Option<Vec<String>>,
    pub listings_provider_id: Option<String>,
    pub listings_channel_id: Option<String>,
    pub listings_path: Option<String>,
    pub listings_id: Option<String>,
    pub listings_channel_name: Option<String>,
    pub listings_channel_number: Option<String>,
    pub affiliate_call_sign: Option<String>,
    pub sync_status: Option<crate::enums::SyncJobItemStatus>,
    pub timer_type: Option<crate::enums::LiveTvTimerType>,
    pub current_program: Option<Box<BaseItemDto>>,
}

#[cfg(test)]
mod tests {
    use super::BaseItemDto;

    #[test]
    fn serializes_codec_identity_fields_with_emby_names() {
        let value = serde_json::to_value(BaseItemDto {
            guid: Some("0123456789abcdef".into()),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            average_frame_rate: Some(24.0),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(value["Guid"], "0123456789abcdef");
        assert_eq!(value["VideoCodec"], "h264");
        assert_eq!(value["AudioCodec"], "aac");
        assert_eq!(value["AverageFrameRate"], 24.0);
        assert!(value.get("RealFrameRate").is_none());
    }
}
