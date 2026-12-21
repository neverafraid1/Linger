//! Session-related DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};

/// Client capabilities reported during session registration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ClientCapabilities {
    pub playable_media_types: Vec<String>,
    pub supported_commands: Vec<String>,
    pub supports_media_control: bool,
    pub supports_content_uploading: bool,
    pub message_callback_url: Option<String>,
    pub supports_persistent_identifier: bool,
    pub supports_sync: bool,
    pub device_profile: Option<serde_json::Value>,
    pub app_store_url: Option<String>,
    pub icon_url: Option<String>,
}

/// Represents an active client session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SessionInfo {
    pub play_state: Option<serde_json::Value>,
    pub additional_users: Vec<serde_json::Value>,
    pub capabilities: Option<ClientCapabilities>,
    pub remote_end_point: Option<String>,
    pub playable_media_types: Vec<String>,
    pub playlist_item_id: Option<String>,
    pub id: Option<String>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub client: Option<String>,
    pub last_activity_date: Option<chrono::DateTime<chrono::Utc>>,
    pub last_playback_check_in: Option<chrono::DateTime<chrono::Utc>>,
    pub device_name: Option<String>,
    pub device_type: Option<String>,
    pub now_playing_item: Option<serde_json::Value>,
    pub device_id: Option<String>,
    pub application_version: Option<String>,
    pub is_active: bool,
    pub supports_media_control: bool,
    pub supports_remote_control: bool,
    pub has_custom_device_name: bool,
    pub playlist_index: Option<i32>,
    pub playlist_length: Option<i32>,
    pub server_id: Option<String>,
    pub user_primary_image_tag: Option<String>,
    pub supported_commands: Vec<String>,
    pub protocol: Option<String>,
    pub internal_device_id: Option<i64>,
}

/// Item entry in the current play queue reported by Emby clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct QueueItem {
    pub id: serde_json::Value,
    pub playlist_item_id: Option<String>,
}

/// Playback progress report sent by clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackProgressInfo {
    pub can_seek: Option<bool>,
    pub now_playing_queue: Vec<QueueItem>,
    pub playlist_item_id: Option<String>,
    pub item_id: Option<String>,
    pub session_id: Option<String>,
    pub media_source_id: Option<String>,
    pub position_ticks: Option<i64>,
    pub played_to_completion: Option<bool>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub volume_level: Option<i32>,
    pub is_muted: Option<bool>,
    pub is_paused: Option<bool>,
    pub play_method: Option<crate::enums::PlayMethod>,
    pub live_stream_id: Option<String>,
    pub play_session_id: Option<String>,
    pub repeat_mode: Option<crate::enums::RepeatMode>,
    pub sleep_timer_mode: Option<String>,
    pub shuffle: Option<bool>,
    pub subtitle_offset: Option<i32>,
    pub playback_rate: Option<f64>,
    pub playlist_item_ids: Vec<String>,
    pub playlist_index: Option<i32>,
    pub playlist_length: Option<i32>,
    pub event_name: Option<crate::enums::ProgressEvent>,
}

/// User-specific playback data for a media item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserItemDataDto {
    pub rating: Option<f64>,
    pub played_percentage: Option<f64>,
    pub unplayed_item_count: Option<i32>,
    pub playback_position_ticks: i64,
    pub play_count: i32,
    pub is_favorite: bool,
    pub likes: Option<bool>,
    pub last_played_date: Option<chrono::DateTime<chrono::Utc>>,
    pub played: bool,
    pub key: Option<String>,
    pub item_id: Option<String>,
}
