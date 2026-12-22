//! Miscellaneous DTOs for Emby API compatibility.

use serde::{Deserialize, Serialize};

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
