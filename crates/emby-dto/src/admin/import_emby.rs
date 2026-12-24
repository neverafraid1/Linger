//! Preview, start, list and cancel Emby imports. Deleting a finished job returns 204.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationPreviewRequest {
    pub server_url: String,
    pub api_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationRequest {
    pub server_url: String,
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub expected_server_id: Option<String>,
    #[serde(default)]
    pub library_ids: Vec<String>,
    #[serde(default)]
    pub user_ids: Vec<String>,
    #[serde(default)]
    pub import_all_libraries: bool,
    #[serde(default)]
    pub import_all_users: bool,
    #[serde(default)]
    pub path_mappings: Vec<EmbyMigrationPathMapping>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub user_mappings: Vec<EmbyMigrationUserMapping>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub import_user_data: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub import_playlists: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub replace_existing_playlists: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub import_playback_history: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub playback_history_days: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub source_tz_offset_minutes: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationPathMapping {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationUserMapping {
    pub source_user_id: String,
    pub target_user_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationPreview {
    pub server_name: String,
    pub server_version: String,
    pub server_id: String,
    pub libraries: Vec<EmbyMigrationLibrary>,
    pub users: Vec<EmbyMigrationUser>,
    pub existing_users: Vec<EmbyMigrationTargetUser>,
    pub playback_reporting_available: bool,
    pub current_playback_retention_days: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationLibrary {
    pub id: String,
    pub guid: Option<String>,
    pub item_id: String,
    pub primary_image_item_id: Option<String>,
    pub primary_image_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub primary_image_data_url: Option<String>,
    pub name: String,
    pub collection_type: String,
    pub locations: Vec<String>,
    #[serde(default)]
    pub missing_locations: Vec<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, unknown>"))]
    pub library_options: Value,
    pub supported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationUser {
    pub id: String,
    pub name: String,
    pub has_password: bool,
    pub primary_image_tag: Option<String>,
    // The source server can include policy and configuration keys unknown to Linlang.
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, unknown>"))]
    pub policy: Value,
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, unknown>"))]
    pub configuration: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationTargetUser {
    pub id: Uuid,
    pub name: String,
    pub is_administrator: bool,
    pub is_disabled: bool,
    pub source_server_id: Option<String>,
    pub source_user_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum EmbyImportAcceptedState {
    Queued,
    Cancelling,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportAccepted {
    pub id: Uuid,
    pub state: EmbyImportAcceptedState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum EmbyImportJobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum EmbyImportLibraryState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// The list endpoint flattens the job row alongside its library rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportJob {
    pub id: Uuid,
    pub scope: String,
    pub source_url: String,
    pub state: EmbyImportJobState,
    pub phase: String,
    pub current_name: Option<String>,
    pub current_type: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub processed: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub imported: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub skipped: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub failed: i64,
    pub message: String,
    pub error: Option<String>,
    pub summary_json: Option<EmbyMigrationSummary>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub libraries: Vec<EmbyImportJobLibrary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportJobLibrary {
    pub job_id: Uuid,
    pub source_library_id: String,
    pub name: String,
    pub collection_type: String,
    pub state: EmbyImportLibraryState,
    pub error: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportFailureItem {
    pub stage: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub library_name: Option<String>,
    pub item_name: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_type: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub path: Option<String>,
    pub error: String,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// Newly queued jobs have an empty JSON object until the first progress update.
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationSummary {
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub libraries: Option<EmbyMigrationModuleSummary>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub collections: Option<EmbyMigrationModuleSummary>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub users: Option<EmbyMigrationModuleSummary>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub user_data: Option<EmbyMigrationModuleSummary>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub playlists: Option<EmbyMigrationModuleSummary>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub playback_history: Option<EmbyMigrationModuleSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub failures: Vec<EmbyImportFailureItem>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub failures_truncated: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EmbyMigrationModuleSummary {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub imported: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub linked: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub deferred: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub skipped: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub failed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    const ID: &str = "b83f00e5-e555-4ab4-9a54-52f1567fc59b";

    #[test]
    fn legacy_summaries_default_and_omit_empty_failure_details() -> serde_json::Result<()> {
        let legacy = json!({
            "Libraries": {"Imported": 1, "Linked": 0, "Deferred": 0, "Skipped": 0, "Failed": 2}
        });
        let summary: EmbyMigrationSummary = from_value(legacy.clone())?;
        assert!(summary.failures.is_empty());
        assert_eq!(summary.failures_truncated, 0);
        assert_eq!(to_value(summary)?, legacy);
        Ok(())
    }

    #[test]
    fn summary_round_trips_full_and_minimal_failure_details() -> serde_json::Result<()> {
        assert_wire::<EmbyMigrationSummary>(json!({
            "Failures": [
                {
                    "Stage": "artwork", "LibraryName": "Movies", "ItemName": "Example",
                    "ItemType": "Movie", "Path": "/movies/example.mkv", "Error": "Invalid image"
                },
                {"Stage": "user", "ItemName": "Ada", "Error": "Missing user"}
            ],
            "FailuresTruncated": 5
        }))
    }

    #[cfg(feature = "ts-bindings")]
    #[test]
    fn summary_bindings_expose_optional_failure_details() {
        let declaration = <EmbyMigrationSummary as ts_rs::TS>::decl();
        assert!(declaration.contains("Failures?: Array<EmbyImportFailureItem>,"));
        assert!(declaration.contains("FailuresTruncated?: number,"));
    }

    #[test]
    fn preview_preserves_source_objects_and_omits_missing_image_data() -> serde_json::Result<()> {
        assert_wire::<EmbyMigrationPreviewRequest>(json!({
            "ServerUrl": "https://media.example.org", "ApiKey": "example"
        }))?;
        assert_wire::<EmbyMigrationPreview>(json!({
            "ServerName": "Source", "ServerVersion": "4.9", "ServerId": "source-id",
            "Libraries": [{
                "Id": "12", "Guid": null, "ItemId": "12", "PrimaryImageItemId": null,
                "PrimaryImageTag": null, "Name": "Movies", "CollectionType": "movies",
                "Locations": ["/old"], "MissingLocations": ["/old"],
                "LibraryOptions": {"PathInfos": [{"Path": "/old"}]}, "Supported": true
            }],
            "Users": [{
                "Id": "source-user", "Name": "Ada", "HasPassword": false,
                "PrimaryImageTag": null, "Policy": {"IsAdministrator": true},
                "Configuration": {"SubtitleMode": "Default"}
            }],
            "ExistingUsers": [{
                "Id": ID, "Name": "Ada", "IsAdministrator": true, "IsDisabled": false,
                "SourceServerId": null, "SourceUserId": null
            }],
            "PlaybackReportingAvailable": true, "CurrentPlaybackRetentionDays": 90
        }))
    }

    #[test]
    fn import_defaults_and_mappings_preserve_null_targets() -> serde_json::Result<()> {
        let minimal = json!({"ServerUrl": "https://media.example.org", "ApiKey": "example"});
        let request: EmbyMigrationRequest = from_value(minimal)?;
        assert_eq!(
            to_value(request)?,
            json!({
                "ServerUrl": "https://media.example.org", "ApiKey": "example",
                "LibraryIds": [], "UserIds": [],
                "ImportAllLibraries": false, "ImportAllUsers": false,
                "PathMappings": [], "UserMappings": [], "ImportUserData": false,
                "ImportPlaylists": false, "ReplaceExistingPlaylists": false,
                "ImportPlaybackHistory": false
            })
        );
        assert_wire::<EmbyMigrationRequest>(json!({
            "ServerUrl": "https://media.example.org", "ApiKey": "example",
            "ExpectedServerId": "source-id", "LibraryIds": ["12"], "UserIds": ["a", "b"],
            "ImportAllLibraries": false, "ImportAllUsers": false,
            "PathMappings": [{"From": "/old", "To": "/new"}],
            "UserMappings": [
                {"SourceUserId": "a", "TargetUserId": null},
                {"SourceUserId": "b", "TargetUserId": ID}
            ],
            "ImportUserData": true, "ImportPlaylists": true, "ReplaceExistingPlaylists": false,
            "ImportPlaybackHistory": true, "PlaybackHistoryDays": 90, "SourceTzOffsetMinutes": 480
        }))
    }

    #[test]
    fn accepted_states_and_flattened_job_rows_match_the_list() -> serde_json::Result<()> {
        for state in ["Queued", "Cancelling", "Cancelled"] {
            assert_wire::<EmbyImportAccepted>(json!({"Id": ID, "State": state}))?;
        }
        assert_wire::<Vec<EmbyImportJob>>(json!([{
            "Id": ID, "Scope": "Libraries", "SourceUrl": "https://media.example.org/",
            "State": "Queued", "Phase": "queued", "CurrentName": null, "CurrentType": null,
            "Processed": 0, "Total": 0, "Imported": 0, "Skipped": 0, "Failed": 0,
            "Message": "Queued", "Error": null, "SummaryJson": {},
            "CreatedAt": "2026-12-23T01:00:00Z", "StartedAt": null, "CompletedAt": null,
            "Libraries": [{
                "JobId": ID, "SourceLibraryId": "12", "Name": "Movies",
                "CollectionType": "movies", "State": "Pending", "Error": null
            }]
        }]))?;
        let counts = json!({"Imported": 1, "Linked": 2, "Deferred": 3, "Skipped": 4, "Failed": 0});
        assert_wire::<EmbyMigrationSummary>(json!({
            "Libraries": counts, "Collections": counts, "Users": counts,
            "UserData": counts, "Playlists": counts, "PlaybackHistory": counts
        }))
    }
}
