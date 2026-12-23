//! Scrobble account, device authorization, sync and log contracts.
//! Disconnect, updating options and deleting logs return 204.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{default_true, deserialize_media_id_vec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum ScrobbleProviderId {
    Trakt,
    DuckLog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleAvailableLibrary {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleStatus {
    pub provider: ScrobbleProviderId,
    pub display_name: String,
    pub configured: bool,
    pub connected: bool,
    pub enabled: bool,
    pub remote_username: Option<String>,
    pub supports_collection: bool,
    pub scrobble_enabled: bool,
    pub sync_manual_playstate: bool,
    pub sync_favorites: bool,
    pub sync_collection: bool,
    pub import_watched_enabled: bool,
    pub import_playback_progress: bool,
    pub skip_unwatched_import: bool,
    pub excluded_library_ids: Vec<String>,
    pub available_libraries: Vec<ScrobbleAvailableLibrary>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleDeviceCodeStart {
    pub user_code: String,
    pub verification_url: String,
    pub activate_url: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub expires_in: u64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub interval: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ScrobbleDevicePollStatus {
    Pending,
    Authorized,
    Expired,
    Denied,
    NotFound,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleDevicePollResult {
    pub status: ScrobbleDevicePollStatus,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub interval: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub remote_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleOptionsPayload {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub scrobble_enabled: bool,
    #[serde(default = "default_true")]
    pub sync_manual_playstate: bool,
    #[serde(default)]
    pub sync_favorites: bool,
    #[serde(default)]
    pub sync_collection: bool,
    #[serde(default = "default_true")]
    pub import_watched_enabled: bool,
    #[serde(default = "default_true")]
    pub import_playback_progress: bool,
    #[serde(default = "default_true")]
    pub skip_unwatched_import: bool,
    #[serde(default, deserialize_with = "deserialize_media_id_vec")]
    pub excluded_library_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct ScrobbleImportQuery {
    #[serde(alias = "forceFull", alias = "force_full")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub force_full: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleImportReport {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub movies_marked: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub episodes_marked: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub unmarked: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub progress_updated: usize,
    pub skipped_unchanged: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleExportReport {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub movies_exported: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub episodes_exported: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub collection_exported: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ScrobbleLogEntry {
    pub timestamp: DateTime<Utc>,
    pub provider: String,
    pub action: String,
    pub success: bool,
    pub detail: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn status_keeps_nulls_while_poll_omits_absent_details() -> serde_json::Result<()> {
        assert_wire::<ScrobbleStatus>(json!({
            "Provider": "ducklog", "DisplayName": "DuckLog", "Configured": true,
            "Connected": false, "Enabled": false, "RemoteUsername": null,
            "SupportsCollection": false, "ScrobbleEnabled": true, "SyncManualPlaystate": true,
            "SyncFavorites": false, "SyncCollection": false, "ImportWatchedEnabled": true,
            "ImportPlaybackProgress": true, "SkipUnwatchedImport": true, "ExcludedLibraryIds": [],
            "AvailableLibraries": [{"Id": "10", "Name": "Films"}],
            "LastSyncAt": null, "LastError": null
        }))?;
        assert_wire::<ScrobbleDeviceCodeStart>(json!({
            "UserCode": "A1B2", "VerificationUrl": "https://example.org/verify",
            "ActivateUrl": "https://example.org/activate", "ExpiresIn": 600, "Interval": 5
        }))?;
        assert_wire::<ScrobbleDevicePollResult>(json!({"Status": "not_found", "Interval": 5}))?;
        assert_wire::<ScrobbleDevicePollResult>(json!({
            "Status": "authorized", "Interval": 5, "RemoteUsername": "ada"
        }))?;
        assert_wire::<ScrobbleDevicePollResult>(json!({
            "Status": "denied", "Interval": 5, "Error": "Denied"
        }))
    }

    #[test]
    fn options_use_service_defaults_and_coerce_media_ids() -> serde_json::Result<()> {
        let ids = json!({"ExcludedLibraryIds": [10, "11"]});
        let options: ScrobbleOptionsPayload = from_value(ids)?;
        assert_eq!(
            to_value(options)?,
            json!({
                "Enabled": true, "ScrobbleEnabled": true, "SyncManualPlaystate": true,
                "SyncFavorites": false, "SyncCollection": false, "ImportWatchedEnabled": true,
                "ImportPlaybackProgress": true, "SkipUnwatchedImport": true,
                "ExcludedLibraryIds": ["10", "11"]
            })
        );
        let empty: ScrobbleOptionsPayload = from_value(json!({"ExcludedLibraryIds": null}))?;
        assert!(empty.excluded_library_ids.is_empty());
        let invalid = json!({"ExcludedLibraryIds": [1.5]});
        assert!(from_value::<ScrobbleOptionsPayload>(invalid).is_err());
        Ok(())
    }

    #[test]
    fn sync_query_reports_and_log_array_match_the_handlers() -> serde_json::Result<()> {
        for key in ["ForceFull", "forceFull", "force_full"] {
            let query: ScrobbleImportQuery = from_value(json!({(key): true}))?;
            assert_eq!(to_value(query)?, json!({"ForceFull": true}));
        }
        assert_wire::<ScrobbleImportReport>(json!({
            "MoviesMarked": 1, "EpisodesMarked": 2, "Unmarked": 0,
            "ProgressUpdated": 3, "SkippedUnchanged": false
        }))?;
        assert_wire::<ScrobbleExportReport>(json!({
            "MoviesExported": 1, "EpisodesExported": 0, "CollectionExported": 1
        }))?;
        assert_wire::<Vec<ScrobbleLogEntry>>(json!([{
            "Timestamp": "2026-12-23T10:00:00Z", "Provider": "trakt",
            "Action": "oauth.connect", "Success": true, "Detail": "Connected"
        }]))
    }
}
