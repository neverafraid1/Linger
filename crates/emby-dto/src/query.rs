//! Query result DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};

/// Generic paginated query result.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct QueryResult<T> {
    pub items: Vec<T>,
    pub total_record_count: i32,
    #[serde(skip_serializing)]
    pub start_index: i32,
}

/// Counts of various item types in a library.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ItemCounts {
    pub movie_count: i32,
    pub series_count: i32,
    pub episode_count: i32,
    pub artist_count: i32,
    pub program_count: i32,
    pub trailer_count: i32,
    pub song_count: i32,
    pub album_count: i32,
    pub music_video_count: i32,
    pub box_set_count: i32,
    pub book_count: i32,
    pub game_count: i32,
    pub game_system_count: i32,
    pub item_count: i32,
}
