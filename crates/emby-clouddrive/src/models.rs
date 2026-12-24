//! Emby-compatible JSON response DTOs mirroring official `ApiModels.cs` 1:1.

pub use emby_dto::admin::clouddrive::CloudDrivePathMapping as PathMappingDto;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudDriveInfoDto {
    pub plugin_version: String,
    pub server_kind: String,
    pub cloud_drive_url: String,
    pub connected: bool,
    pub authenticated: bool,
    pub cloud_drive_version: String,
    pub account_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PathMappingsDto {
    pub mappings: Vec<PathMappingDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudAccountDto {
    pub server_path: String,
    pub cloud_path: String,
    pub api_name: String,
    pub user_name: String,
    pub nick_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CloudAccountsDto {
    pub clouds: Vec<CloudAccountDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChangeMonitorStatusDto {
    pub enabled: bool,
    pub running: bool,
    pub connected: bool,
    pub changes_received: i64,
    pub paths_reported: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_change_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub recent: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PrefetchStatusDto {
    pub enabled: bool,
    pub running: bool,
    pub head_megabytes: i32,
    pub starts: i64,
    pub next_file_hints: i64,
    pub readers_closed: i64,
    pub direct_skips: i64,
    pub direct_paths: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub recent: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DirectPlaybackResultDto {
    pub accepted: bool,
    pub direct: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotifyFolderResultDto {
    pub refreshed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl NotifyFolderResultDto {
    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ResolveResultDto {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_path: Option<String>,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ResolveResultDto {
    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }
}
