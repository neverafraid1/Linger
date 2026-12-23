//! Admin playback statistics. History deletion takes a numeric path ID and returns 204.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackStatsSummaryQuery {
    #[serde(alias = "days")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub days: Option<i32>,
    #[serde(alias = "userId", alias = "user_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub user_id: Option<String>,
    #[serde(alias = "itemType", alias = "item_type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_type: Option<String>,
    #[serde(alias = "tzOffsetMinutes", alias = "tz_offset_minutes")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub tz_offset_minutes: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct PlaybackHistoryQuery {
    #[serde(alias = "days")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub days: Option<i32>,
    #[serde(alias = "userId", alias = "user_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub user_id: Option<String>,
    #[serde(alias = "itemType", alias = "item_type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_type: Option<String>,
    #[serde(alias = "search")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub search: Option<String>,
    #[serde(alias = "client")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub client: Option<String>,
    #[serde(alias = "device")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub device: Option<String>,
    #[serde(alias = "remoteAddress", alias = "remote_address")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub remote_address: Option<String>,
    #[serde(alias = "tzOffsetMinutes", alias = "tz_offset_minutes")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub tz_offset_minutes: Option<i32>,
    #[serde(alias = "startIndex", alias = "start_index")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | null"))]
    pub start_index: Option<i64>,
    #[serde(alias = "limit")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | null"))]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsSummary {
    pub enabled: bool,
    pub totals: PlaybackStatsTotals,
    pub daily_trend: Vec<PlaybackDailyPoint>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, number>"))]
    pub hourly_heatmap: BTreeMap<String, i64>,
    pub top_movies: Vec<PlaybackMediaRank>,
    pub top_shows: Vec<PlaybackMediaRank>,
    pub top_users: Vec<PlaybackUserRank>,
    pub by_client: Vec<PlaybackBreakdownItem>,
    pub by_device: Vec<PlaybackBreakdownItem>,
    pub by_method: Vec<PlaybackBreakdownItem>,
    pub by_item_type: Vec<PlaybackBreakdownItem>,
    pub library_assets: LibraryAssetSummary,
    pub users: Vec<PlaybackStatsUserOption>,
    pub item_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsUserOption {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsTotals {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_plays: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_duration_secs: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub active_users: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub direct_play_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub direct_stream_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub transcode_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub other_method_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackDailyPoint {
    pub date: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub play_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub duration_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackMediaRank {
    pub label: String,
    pub item_id: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub duration_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackUserRank {
    pub user_id: String,
    pub user_name: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub play_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub duration_secs: i64,
    pub last_played_at: DateTime<Utc>,
    pub last_item_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackBreakdownItem {
    pub label: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub duration_secs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct LibraryAssetBucket {
    pub label: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct LibraryAssetSummary {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub movie_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub series_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub episode_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_runtime_ticks: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub local_storage_bytes: i64,
    pub by_resolution: Vec<LibraryAssetBucket>,
    pub by_video_codec: Vec<LibraryAssetBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackHistoryPage {
    pub items: Vec<PlaybackHistoryEntry>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_record_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackHistoryEntry {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub id: i64,
    pub started_at: DateTime<Utc>,
    pub user_id: String,
    pub user_name: String,
    pub item_id: String,
    pub item_type: String,
    pub item_name: String,
    pub series_name: Option<String>,
    pub playback_method: String,
    pub client_name: String,
    pub device_name: String,
    pub remote_address: String,
    pub play_duration_secs: i32,
    pub pause_duration_secs: i32,
    pub net_duration_secs: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsSettings {
    pub enabled: bool,
    pub retention_days: i32,
    pub ignore_short_plays: bool,
    pub min_duration_secs: i32,
    pub ignored_user_ids: Vec<String>,
    // GET includes the user choices. POST returns only the saved settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub available_users: Option<Vec<PlaybackStatsUserOption>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct UpdatePlaybackStatsSettingsPayload {
    pub enabled: bool,
    pub retention_days: i32,
    pub ignore_short_plays: bool,
    pub min_duration_secs: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub ignored_user_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsCleanupRequest {
    // The handler trims and lowercases the input before validating the mode.
    #[cfg_attr(feature = "ts-bindings", ts(type = "'expired' | 'unknown_users'"))]
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackStatsCleanupResult {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub deleted_count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn query_aliases_serialize_to_pascal_case() -> serde_json::Result<()> {
        let summary: PlaybackStatsSummaryQuery = from_value(json!({
            "days": 30, "userId": "a", "item_type": "Movie", "tzOffsetMinutes": 480
        }))?;
        assert_eq!(
            to_value(summary)?,
            json!({"Days": 30, "UserId": "a", "ItemType": "Movie", "TzOffsetMinutes": 480})
        );
        let history: PlaybackHistoryQuery = from_value(json!({
            "days": 7, "user_id": "a", "itemType": "Episode", "search": "test",
            "client": "Web", "device": "Browser", "remote_address": "127.0.0.1",
            "tz_offset_minutes": 0, "startIndex": 5, "limit": 25
        }))?;
        assert_eq!(
            to_value(history)?,
            json!({
                "Days": 7, "UserId": "a", "ItemType": "Episode", "Search": "test",
                "Client": "Web", "Device": "Browser", "RemoteAddress": "127.0.0.1",
                "TzOffsetMinutes": 0, "StartIndex": 5, "Limit": 25
            })
        );
        assert_wire::<PlaybackHistoryQuery>(json!({}))
    }

    #[test]
    fn summary_has_named_ranks_breakdowns_and_numeric_heatmap() -> serde_json::Result<()> {
        let bucket = json!({"Label": "Web", "Count": 1, "DurationSecs": 600});
        assert_wire::<PlaybackStatsSummary>(json!({
            "Enabled": true,
            "Totals": {
                "TotalPlays": 1, "TotalDurationSecs": 600, "ActiveUsers": 1,
                "DirectPlayCount": 1, "DirectStreamCount": 0, "TranscodeCount": 0,
                "OtherMethodCount": 0
            },
            "DailyTrend": [{"Date": "2026-12-23", "PlayCount": 1, "DurationSecs": 600}],
            "HourlyHeatmap": {"3-10": 1},
            "TopMovies": [{"Label": "Film", "ItemId": "42", "Count": 1, "DurationSecs": 600}],
            "TopShows": [],
            "TopUsers": [{
                "UserId": "a", "UserName": "Ada", "PlayCount": 1, "DurationSecs": 600,
                "LastPlayedAt": "2026-12-23T10:00:00Z", "LastItemName": "Film"
            }],
            "ByClient": [bucket], "ByDevice": [], "ByMethod": [], "ByItemType": [],
            "LibraryAssets": {
                "MovieCount": 1, "SeriesCount": 0, "EpisodeCount": 0,
                "TotalRuntimeTicks": 6000000000_i64, "LocalStorageBytes": 5000000000_i64,
                "ByResolution": [{"Label": "1080p", "Count": 1}], "ByVideoCodec": []
            },
            "Users": [{"Id": "a", "Name": "Ada"}], "ItemTypes": ["Movie"]
        }))
    }

    #[test]
    fn history_and_cleanup_keep_numeric_ids_and_counts() -> serde_json::Result<()> {
        assert_wire::<PlaybackHistoryPage>(json!({
            "Items": [{
                "Id": 5000000000_i64, "StartedAt": "2026-12-23T10:00:00Z",
                "UserId": "a", "UserName": "Ada", "ItemId": "", "ItemType": "Movie",
                "ItemName": "Film", "SeriesName": null, "PlaybackMethod": "DirectPlay",
                "ClientName": "Web", "DeviceName": "Browser", "RemoteAddress": "127.0.0.1",
                "PlayDurationSecs": 70, "PauseDurationSecs": 5, "NetDurationSecs": 65
            }],
            "TotalRecordCount": 1
        }))?;
        for mode in ["expired", "unknown_users", " EXPIRED "] {
            assert_wire::<PlaybackStatsCleanupRequest>(json!({"Mode": mode}))?;
        }
        assert_wire::<PlaybackStatsCleanupResult>(json!({"DeletedCount": 3}))
    }

    #[test]
    fn settings_get_includes_user_choices_and_post_omits_them() -> serde_json::Result<()> {
        let mut settings = json!({
            "Enabled": true, "RetentionDays": 30, "IgnoreShortPlays": true, "MinDurationSecs": 15
        });
        assert_wire::<UpdatePlaybackStatsSettingsPayload>(settings.clone())?;
        settings["IgnoredUserIds"] = json!([]);
        assert_wire::<UpdatePlaybackStatsSettingsPayload>(settings.clone())?;
        assert_wire::<PlaybackStatsSettings>(settings.clone())?;
        settings["AvailableUsers"] = json!([{"Id": "a", "Name": "Ada"}]);
        assert_wire::<PlaybackStatsSettings>(settings)
    }
}
