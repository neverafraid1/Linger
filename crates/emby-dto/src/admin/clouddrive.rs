//! CloudDrive configuration and connection tests share a partial update payload.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CloudDriveConfigView {
    pub cloud_drive_url: String,
    pub has_api_token: bool,
    pub username: String,
    pub has_password: bool,
    pub enable_library_refresh: bool,
    pub enable_playback_prefetch: bool,
    pub prefetch_head_megabytes: i32,
    pub path_prefix_overrides: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateCloudDriveConfigPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub cloud_drive_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub api_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_api_token: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_password: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enable_library_refresh: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enable_playback_prefetch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub prefetch_head_megabytes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub path_prefix_overrides: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CloudDrivePathMapping {
    pub server_prefix: String,
    pub cloud_path: String,
    pub is_mounted: bool,
    pub local_mount: bool,
    pub read_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CloudDriveTestResult {
    pub ok: bool,
    pub connected: bool,
    pub authenticated: bool,
    pub system_ready: bool,
    pub account_name: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub mount_count: usize,
    pub mappings: Vec<CloudDrivePathMapping>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::json;

    #[test]
    fn patch_preserves_explicit_clears_and_config_exposes_only_flags() -> serde_json::Result<()> {
        assert_wire::<UpdateCloudDriveConfigPayload>(json!({}))?;
        assert_wire::<UpdateCloudDriveConfigPayload>(json!({
            "ApiToken": "example", "ClearApiToken": false, "ClearPassword": true,
            "Username": "ada", "Password": "", "EnablePlaybackPrefetch": false
        }))?;
        assert_wire::<CloudDriveConfigView>(json!({
            "CloudDriveUrl": "http://localhost:19798", "HasApiToken": true, "Username": "ada",
            "HasPassword": false, "EnableLibraryRefresh": true, "EnablePlaybackPrefetch": false,
            "PrefetchHeadMegabytes": 16, "PathPrefixOverrides": "/mnt=>/media"
        }))
    }

    #[test]
    fn test_result_omits_error_on_success_and_keeps_mappings() -> serde_json::Result<()> {
        assert_wire::<CloudDriveTestResult>(json!({
            "Ok": true, "Connected": true, "Authenticated": true, "SystemReady": true,
            "AccountName": "ada", "MountCount": 1, "Mappings": [{
                "ServerPrefix": "/mnt", "CloudPath": "/media", "IsMounted": true,
                "LocalMount": false, "ReadOnly": true
            }]
        }))?;
        assert_wire::<CloudDriveTestResult>(json!({
            "Ok": false, "Connected": false, "Authenticated": false, "SystemReady": false,
            "AccountName": "", "MountCount": 0, "Mappings": [], "Error": "Offline"
        }))
    }
}
