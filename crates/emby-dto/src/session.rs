//! Session-related DTOs for Emby API compatibility.

use serde::{Deserialize, Serialize};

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
