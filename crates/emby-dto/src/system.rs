//! System-related DTOs for Emby API v4.9.3.0

use serde::{Deserialize, Serialize};

/// Full system information (authenticated endpoint).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SystemInfo {
    pub system_update_level: Option<crate::enums::PackageVersionClass>,
    pub operating_system_display_name: Option<String>,
    pub package_name: Option<String>,
    pub has_pending_restart: bool,
    pub is_shutting_down: bool,
    pub supports_library_monitor: bool,
    pub web_socket_port_number: Option<i32>,
    pub completed_installations: Vec<serde_json::Value>,
    pub can_self_restart: bool,
    pub can_self_update: bool,
    pub can_launch_web_browser: bool,
    pub program_data_path: Option<String>,
    pub items_by_name_path: Option<String>,
    pub cache_path: Option<String>,
    pub log_path: Option<String>,
    pub internal_metadata_path: Option<String>,
    pub transcoding_temp_path: Option<String>,
    pub http_server_port_number: Option<i32>,
    pub supports_https: bool,
    pub https_port_number: Option<i32>,
    pub has_update_available: bool,
    pub supports_auto_run_at_startup: bool,
    pub hardware_acceleration_requires_premiere: bool,
    pub local_address: Option<String>,
    pub local_addresses: Vec<String>,
    pub wan_address: Option<String>,
    pub remote_addresses: Vec<String>,
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub operating_system: Option<String>,
    pub id: Option<String>,
    /// Emby Web 用此字段判断是否需要跳转到 Setup Wizard
    pub startup_wizard_completed: bool,
    // 以下字段真实 Emby 会返回，Web UI 可能用到
    pub has_image_enhancers: bool,
    pub supports_local_port_configuration: bool,
    pub supports_wake_server: bool,
    pub wake_on_lan_info: Vec<serde_json::Value>,
    pub is_in_maintenance_mode: bool,
}

/// 公开用户信息（unauthenticated endpoint）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct PublicSystemInfo {
    pub local_addresses: Vec<String>,
    pub remote_addresses: Vec<String>,
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub id: Option<String>,
    /// Jellyfin Web 用此字段判断是否需要跳转到 Setup Wizard
    pub startup_wizard_completed: bool,
}

/// An entry in the activity log.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ActivityLogEntry {
    pub id: Option<i64>,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub short_overview: Option<String>,
    #[serde(rename = "Type")]
    pub entry_type: Option<String>,
    pub item_id: Option<String>,
    pub date: Option<chrono::DateTime<chrono::Utc>>,
    pub user_id: Option<String>,
    pub user_primary_image_tag: Option<String>,
    pub severity: Option<crate::enums::LoggingLogSeverity>,
}

/// Information about a scheduled task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TaskInfo {
    pub name: Option<String>,
    pub state: Option<crate::enums::TaskState>,
    pub current_progress_percentage: Option<f64>,
    pub id: Option<String>,
    pub last_execution_result: Option<serde_json::Value>,
    pub triggers: Vec<serde_json::Value>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub is_hidden: bool,
    pub key: Option<String>,
}
