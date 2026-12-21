//! Miscellaneous DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::session::ClientCapabilities;

/// Remote image information from metadata providers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct RemoteImageInfo {
    pub provider_name: Option<String>,
    pub url: Option<String>,
    pub thumbnail_url: Option<String>,
    pub height: Option<i32>,
    pub width: Option<i32>,
    pub community_rating: Option<f64>,
    pub vote_count: Option<i32>,
    pub language: Option<String>,
    #[serde(rename = "Type")]
    pub image_type: Option<crate::enums::ImageType>,
    pub rating_type: Option<crate::enums::RatingType>,
}

/// Display preferences for a user's library view.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DisplayPreferencesDto {
    pub id: Option<String>,
    pub view_type: Option<String>,
    pub sort_by: Option<String>,
    pub index_by: Option<String>,
    pub remember_indexing: bool,
    pub primary_image_height: Option<i32>,
    pub primary_image_width: Option<i32>,
    pub custom_prefs: HashMap<String, String>,
    pub scroll_direction: Option<crate::enums::ScrollDirection>,
    pub show_backdrop: bool,
    pub remember_sorting: bool,
    pub sort_order: Option<crate::enums::SortOrder>,
    pub show_sidebar: bool,
    pub client: Option<String>,
}

/// Information about a registered device.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DeviceInfo {
    pub name: Option<String>,
    pub custom_name: Option<String>,
    pub access_token: Option<String>,
    pub id: Option<String>,
    pub last_user_name: Option<String>,
    pub app_name: Option<String>,
    pub app_version: Option<String>,
    pub last_user_id: Option<String>,
    pub date_last_activity: Option<chrono::DateTime<chrono::Utc>>,
    pub capabilities: Option<ClientCapabilities>,
    pub icon_url: Option<String>,
}

/// Result of creating a playlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaylistCreationResult {
    pub id: String,
    pub name: String,
    pub item_added_count: i32,
}

/// Result of adding one or more occurrences to a playlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AddToPlaylistResult {
    pub id: String,
    pub item_added_count: i32,
}

/// Result of creating a collection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CollectionCreationResult {
    pub id: Option<String>,
    pub name: Option<String>,
}

/// Information about an image attached to a library item.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageInfo {
    pub image_type: Option<crate::enums::ImageType>,
    pub image_index: Option<i32>,
    pub image_tag: Option<String>,
    pub path: Option<String>,
    pub blur_hash: Option<String>,
    pub height: Option<i32>,
    pub width: Option<i32>,
    pub size: i64,
}
