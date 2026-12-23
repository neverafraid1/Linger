//! Webhook test, delivery history and metadata provider settings.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{default_true, deserialize_media_id_vec};

fn default_notifier_key() -> String {
    "webhooks".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct UserNotificationInfo {
    #[serde(default = "default_notifier_key")]
    pub notifier_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub setup_module_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub service_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub friendly_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub user_ids: Vec<String>,
    #[serde(default)]
    pub device_ids: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_media_id_vec")]
    pub library_ids: Vec<String>,
    #[serde(default)]
    pub event_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub user_id: Option<String>,
    #[serde(default)]
    pub is_self_notification: bool,
    #[serde(default = "default_true")]
    pub group_items: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, string>"))]
    pub options: HashMap<String, String>,
    // Request-only. Never echo header values to the client.
    #[serde(default, skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "Record<string, string>"))]
    pub custom_headers: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub clear_custom_headers: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub has_custom_headers: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub custom_header_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct WebhookTestResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub status_code: Option<u16>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct WebhookDeliveryRecord {
    pub timestamp: DateTime<Utc>,
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub target_host: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub status_code: Option<u16>,
    pub success: bool,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

/// GET /Linlang/MetadataProviders always includes every key. Unset secrets are null.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct MetadataProviderSettings {
    pub tmdb_api_key: Option<String>,
    pub tmdb_api_key_configured: bool,
    pub tvdb_api_key: Option<String>,
    pub tvdb_api_key_configured: bool,
    pub fanart_api_key: Option<String>,
    pub fanart_api_key_configured: bool,
    pub open_subtitles_api_key: Option<String>,
    pub open_subtitles_api_key_configured: bool,
    pub open_subtitles_username: String,
    pub open_subtitles_username_configured: bool,
    pub open_subtitles_password: Option<String>,
    pub open_subtitles_password_configured: bool,
    pub http_proxy: String,
}

/// Writable provider fields currently posted as part of /System/Configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateMetadataProviderSettingsPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub tmdb_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub tvdb_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub fanart_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub open_subtitles_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub open_subtitles_username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub open_subtitles_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub http_proxy: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn test_payload_accepts_headers_but_never_serializes_their_values() -> serde_json::Result<()> {
        let notification: UserNotificationInfo = from_value(json!({
            "FriendlyName": "Library", "LibraryIds": 12,
            "Options": {"url": "https://example.org/hooks", "enableMultipartFormData": "true"},
            "CustomHeaders": {"X-Example": "private"}, "ClearCustomHeaders": false
        }))?;
        assert!(notification.custom_headers.is_some());
        assert_eq!(notification.clear_custom_headers, Some(false));
        assert_eq!(
            to_value(notification)?,
            json!({
                "NotifierKey": "webhooks", "FriendlyName": "Library", "Enabled": true,
                "UserIds": [], "DeviceIds": [], "LibraryIds": ["12"], "EventIds": [],
                "IsSelfNotification": false, "GroupItems": true,
                "Options": {"url": "https://example.org/hooks", "enableMultipartFormData": "true"}
            })
        );
        assert_wire::<UserNotificationInfo>(json!({
            "NotifierKey": "webhooks", "SetupModuleUrl": "/setup", "ServiceName": "Webhooks",
            "PluginId": "plugin", "FriendlyName": "Library", "Id": "endpoint", "Enabled": true,
            "UserIds": [], "DeviceIds": [], "LibraryIds": ["12"], "EventIds": ["library.new"],
            "UserId": "owner", "IsSelfNotification": false, "GroupItems": false,
            "Options": {"Url": "https://example.org/hooks", "EnableMultipartFormData": "false"},
            "HasCustomHeaders": true, "CustomHeaderNames": ["X-Example"]
        }))
    }

    #[test]
    fn webhook_test_and_delivery_omit_unavailable_status_or_error() -> serde_json::Result<()> {
        assert_wire::<WebhookTestResult>(json!({"Ok": true, "StatusCode": 204, "LatencyMs": 9}))?;
        assert_wire::<WebhookTestResult>(json!({"Ok": false, "LatencyMs": 5, "Error": "Offline"}))?;
        assert_wire::<Vec<WebhookDeliveryRecord>>(json!([{
            "Timestamp": "2026-12-23T10:00:00Z", "EndpointId": "endpoint", "EndpointName": "Test",
            "TargetHost": "example.org", "Event": "library.new", "Success": false,
            "LatencyMs": 5, "Error": "Offline"
        }]))
    }

    #[test]
    fn metadata_has_nullable_secrets_and_an_empty_username() -> serde_json::Result<()> {
        assert_wire::<MetadataProviderSettings>(json!({
            "TmdbApiKey": "********", "TmdbApiKeyConfigured": true,
            "TvdbApiKey": null, "TvdbApiKeyConfigured": false,
            "FanartApiKey": null, "FanartApiKeyConfigured": false,
            "OpenSubtitlesApiKey": null, "OpenSubtitlesApiKeyConfigured": false,
            "OpenSubtitlesUsername": "", "OpenSubtitlesUsernameConfigured": false,
            "OpenSubtitlesPassword": null, "OpenSubtitlesPasswordConfigured": false,
            "HttpProxy": ""
        }))?;
        assert_wire::<UpdateMetadataProviderSettingsPayload>(json!({
            "TmdbApiKey": "", "OpenSubtitlesUsername": "ada", "HttpProxy": "http://localhost:8080"
        }))
    }
}
