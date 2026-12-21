//! User-related DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};

/// User policy controlling permissions and access.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserPolicy {
    pub is_administrator: bool,
    pub is_hidden: bool,
    pub is_disabled: bool,
    pub max_parental_rating: Option<i32>,
    pub blocked_tags: Vec<String>,
    pub enable_user_preference_access: bool,
    pub enable_remote_control_of_other_users: bool,
    pub enable_shared_device_control: bool,
    pub enable_remote_access: bool,
    pub enable_live_tv_management: bool,
    pub enable_live_tv_access: bool,
    pub enable_media_playback: bool,
    pub enable_audio_playback_transcoding: bool,
    pub enable_video_playback_transcoding: bool,
    pub enable_playback_remuxing: bool,
    pub enable_content_deletion: bool,
    pub enable_content_downloading: bool,
    pub enable_subtitle_downloading: bool,
    pub enable_subtitle_management: bool,
    pub enable_sync_transcoding: bool,
    pub enable_media_conversion: bool,
    pub enable_all_devices: bool,
    pub enable_all_channels: bool,
    pub enable_all_folders: bool,
    pub blocked_folders: Option<Vec<String>>,
    pub invalid_login_attempt_count: i32,
    pub enable_public_sharing: bool,
    pub blocked_media_folders: Vec<String>,
    pub remote_client_bitrate_limit: i32,
    pub authentication_provider_id: Option<String>,
    pub excluded_sub_folders: Vec<String>,
    pub simultaneous_stream_limit: i32,
    pub enabled_devices: Vec<String>,
    pub enabled_channels: Vec<String>,
    pub enabled_folders: Vec<String>,
}

/// User configuration preferences.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserConfiguration {
    pub audio_language_preference: Option<String>,
    pub play_default_audio_track: bool,
    pub subtitle_language_preference: Option<String>,
    pub display_missing_episodes: bool,
    pub subtitle_mode: Option<crate::enums::SubtitlePlaybackMode>,
    pub enable_local_password: bool,
    pub ordered_views: Vec<String>,
    pub latest_items_excludes: Vec<String>,
    pub my_media_excludes: Vec<String>,
    pub hide_played_in_latest: bool,
    pub remember_audio_selections: bool,
    pub remember_subtitle_selections: bool,
    pub enable_next_episode_auto_play: bool,
    pub resume_rewind_seconds: i32,
    pub intro_skip_mode: Option<crate::enums::SegmentSkipMode>,
}

/// Full user data transfer object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct UserDto {
    pub name: Option<String>,
    pub server_id: Option<String>,
    pub server_name: Option<String>,
    pub prefix: Option<String>,
    pub connect_user_name: Option<String>,
    pub connect_link_type: Option<crate::enums::ConnectUserLinkType>,
    pub id: Option<String>,
    pub primary_image_tag: Option<String>,
    pub has_password: bool,
    pub has_configured_password: bool,
    pub has_configured_easy_password: bool,
    pub enable_auto_login: Option<bool>,
    pub date_created: Option<String>,
    pub last_login_date: Option<String>,
    pub last_activity_date: Option<String>,
    pub configuration: Option<UserConfiguration>,
    pub policy: Option<UserPolicy>,
    pub primary_image_aspect_ratio: Option<f64>,
}

/// Request body for authenticating by username.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AuthenticateUserByName {
    #[serde(alias = "username")]
    pub username: Option<String>,
    #[serde(alias = "pw")]
    pub pw: Option<String>,
    #[serde(alias = "password")]
    pub password: Option<String>,
}

/// Response from a successful authentication request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AuthenticationResult {
    pub user: Option<UserDto>,
    pub session_info: Option<serde_json::Value>,
    pub access_token: Option<String>,
    pub server_id: Option<String>,
}
