//! Emby 4.10 notification catalog, plugin identifiers, and configuration DTOs.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const NOTIFIER_KEY: &str = "webhooks";
pub const WEBHOOK_PLUGIN_ID: &str = "85a7b1d4-fbda-4e85-a0a2-ac303c9946a4";
pub const SERVICE_NAME: &str = "Webhooks";
pub const SETUP_MODULE_URL: &str = "web/configurationpage?name=webhookeditorjs";
pub const DEFAULT_SERVER_NAME: &str = "Linlang";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationTypeInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub category_id: String,
    pub category_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationCategoryInfo {
    pub id: String,
    pub name: String,
    pub events: Vec<NotificationTypeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationServiceInfo {
    pub name: String,
    pub id: String,
    pub plugin_id: String,
    pub setup_module_url: String,
}

/// Emby `UserNotificationInfo` schema (`openapi.json`) with write-only Linlang
/// custom HTTP header extensions. Standard `Options` strictly remains a
/// `Record<string, string>` map.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserNotificationInfo {
    #[serde(default = "default_notifier_key")]
    pub notifier_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_module_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub friendly_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub user_ids: Vec<String>,
    #[serde(default)]
    pub device_ids: Vec<String>,
    #[serde(
        default,
        deserialize_with = "crate::resource_ids::deserialize_media_id_vec"
    )]
    pub library_ids: Vec<String>,
    #[serde(default)]
    pub event_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default)]
    pub is_self_notification: bool,
    #[serde(default = "default_true")]
    pub group_items: bool,
    #[serde(default)]
    pub options: HashMap<String, String>,
    /// Write-only custom HTTP headers sent by Admin UI on create/update/test.
    /// Never echoed back in GET responses.
    #[serde(default, skip_serializing)]
    pub custom_headers: Option<HashMap<String, String>>,
    /// Write-only flag to clear persisted custom HTTP headers on update/test.
    #[serde(default, skip_serializing)]
    pub clear_custom_headers: Option<bool>,
    /// Read-only indicator showing whether custom headers are configured.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub has_custom_headers: Option<bool>,
    /// Read-only list of configured custom header names (never values).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub custom_header_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationSamplePart {
    pub content_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationSampleInfo {
    pub content_type: String,
    pub parts: Vec<NotificationSamplePart>,
}

fn default_notifier_key() -> String {
    NOTIFIER_KEY.to_string()
}

fn default_true() -> bool {
    true
}

fn category(id: &str, name: &str, events: &[(&str, &str)]) -> NotificationCategoryInfo {
    NotificationCategoryInfo {
        id: id.to_string(),
        name: name.to_string(),
        events: events
            .iter()
            .map(|(event_id, event_name)| NotificationTypeInfo {
                id: (*event_id).to_string(),
                name: (*event_name).to_string(),
                enabled: true,
                category_id: id.to_string(),
                category_name: name.to_string(),
            })
            .collect(),
    }
}

pub fn notification_categories() -> Vec<NotificationCategoryInfo> {
    vec![
        category(
            "library",
            "Library",
            &[
                ("library.new", "New media added"),
                ("library.deleted", "Media deleted"),
            ],
        ),
        category(
            "playback",
            "Playback",
            &[
                ("playback.start", "Playback start"),
                ("playback.pause", "Playback pause"),
                ("playback.unpause", "Playback resume"),
                ("playback.stop", "Playback stop"),
            ],
        ),
        category(
            "userdata",
            "User Data",
            &[
                ("item.markplayed", "Mark played"),
                ("item.markunplayed", "Mark unplayed"),
                ("item.rate", "Favorite changed"),
            ],
        ),
        category(
            "user",
            "Users",
            &[
                ("user.authenticated", "User authenticated"),
                ("user.authenticationfailed", "User authentication failed"),
                ("user.created", "User created"),
                ("user.deleted", "User deleted"),
                ("user.passwordchanged", "User password changed"),
                ("user.policyupdated", "User policy updated"),
            ],
        ),
        category(
            "scheduledtasks",
            "Scheduled Tasks",
            &[
                ("scheduledtasks.completed", "Scheduled task completed"),
                ("scheduledtasks.failed", "Scheduled task failed"),
                ("scheduledtasks.cancelled", "Scheduled task cancelled"),
            ],
        ),
        category(
            "system",
            "System",
            &[
                ("system.serverstartup", "Server startup"),
                ("system.webhooktest", "Webhook test"),
                ("notifications.admin", "Admin notification"),
            ],
        ),
    ]
}

pub fn notification_services() -> Vec<NotificationServiceInfo> {
    vec![NotificationServiceInfo {
        name: SERVICE_NAME.to_string(),
        id: NOTIFIER_KEY.to_string(),
        plugin_id: WEBHOOK_PLUGIN_ID.to_string(),
        setup_module_url: SETUP_MODULE_URL.to_string(),
    }]
}

pub fn default_notification_info() -> UserNotificationInfo {
    let mut options = HashMap::new();
    options.insert("EnableMultipartFormData".to_string(), "true".to_string());
    UserNotificationInfo {
        notifier_key: NOTIFIER_KEY.to_string(),
        setup_module_url: Some(SETUP_MODULE_URL.to_string()),
        service_name: Some(SERVICE_NAME.to_string()),
        plugin_id: Some(WEBHOOK_PLUGIN_ID.to_string()),
        friendly_name: String::new(),
        id: None,
        enabled: true,
        user_ids: Vec::new(),
        device_ids: Vec::new(),
        library_ids: Vec::new(),
        event_ids: Vec::new(),
        user_id: None,
        is_self_notification: false,
        group_items: true,
        options,
        custom_headers: None,
        clear_custom_headers: None,
        has_custom_headers: None,
        custom_header_names: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_contains_emby_standard_events_and_plugin_id() {
        let categories = notification_categories();
        let ids: Vec<&str> = categories
            .iter()
            .flat_map(|cat| cat.events.iter().map(|ev| ev.id.as_str()))
            .collect();
        for expected in [
            "library.new",
            "library.deleted",
            "playback.start",
            "playback.pause",
            "playback.unpause",
            "playback.stop",
            "item.markplayed",
            "item.markunplayed",
            "item.rate",
            "user.authenticated",
            "user.authenticationfailed",
            "user.created",
            "user.deleted",
            "user.passwordchanged",
            "user.policyupdated",
            "scheduledtasks.completed",
            "scheduledtasks.failed",
            "scheduledtasks.cancelled",
            "system.serverstartup",
            "system.webhooktest",
            "notifications.admin",
        ] {
            assert!(ids.contains(&expected), "missing event {expected}");
        }
        let defaults = default_notification_info();
        assert_eq!(defaults.notifier_key, NOTIFIER_KEY);
        assert_eq!(defaults.plugin_id.as_deref(), Some(WEBHOOK_PLUGIN_ID));
        assert_eq!(
            defaults
                .options
                .get("EnableMultipartFormData")
                .map(String::as_str),
            Some("true")
        );
        assert!(defaults.group_items);
    }
}
