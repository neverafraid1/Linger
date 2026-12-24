//! Configuration, live tests, resolution history and cache management for direct links.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{deserialize_opt_media_id_str, deserialize_opt_media_id_vec};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DirectLinkNetworkPolicy {
    #[default]
    WanOnly,
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct DirectLinkConfigView {
    pub enabled: bool,
    // Strip query parameters before populating this field.
    pub resolver_url: String,
    pub has_auth_token: bool,
    pub has_custom_headers: bool,
    pub custom_header_names: Vec<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub timeout_ms: u64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub default_cache_ttl_seconds: u64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub max_cache_ttl_seconds: u64,
    pub network_policy: DirectLinkNetworkPolicy,
    pub enable_for_download: bool,
    pub allow_fallback: bool,
    pub library_ids: Vec<String>,
    pub path_prefixes: Vec<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub cache_entry_count: usize,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateDirectLinkConfigPayload {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enabled: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub resolver_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub expected_resolver_origin: Option<String>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub auth_token: Option<String>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_auth_token: Option<bool>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "Record<string, string>"))]
    pub custom_headers: Option<HashMap<String, String>>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_custom_headers: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub timeout_ms: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub default_cache_ttl_seconds: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub max_cache_ttl_seconds: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub network_policy: Option<DirectLinkNetworkPolicy>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enable_for_download: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub allow_fallback: Option<bool>,
    // Missing or null keeps the current scope. An empty list selects all libraries.
    #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub library_ids: Option<Vec<String>>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub path_prefixes: Option<Vec<String>>,
}

impl fmt::Debug for UpdateDirectLinkConfigPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Resolver URLs may also contain credentials in the query string.
        f.debug_struct("UpdateDirectLinkConfigPayload")
            .field("enabled", &self.enabled)
            .field("has_auth_token", &self.auth_token.is_some())
            .field("has_custom_headers", &self.custom_headers.is_some())
            .finish_non_exhaustive()
    }
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct DirectLinkTestRequest {
    #[serde(default, deserialize_with = "deserialize_opt_media_id_str")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub item_id: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub path: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub request_type: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct DirectLinkTestResult {
    pub ok: bool,
    pub outcome: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub target_host: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub ttl_seconds: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct DirectLinkLogEntry {
    pub timestamp: DateTime<Utc>,
    pub request_type: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_id: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_name: Option<String>,
    pub path: String,
    pub username: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub client_ip: Option<String>,
    pub is_lan: bool,
    pub outcome: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub target_host: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct DirectLinkCacheClearResult {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub cleared_entries: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn config_reports_secret_presence_and_defaults_to_wan_only() -> serde_json::Result<()> {
        assert_eq!(
            DirectLinkNetworkPolicy::default(),
            DirectLinkNetworkPolicy::WanOnly
        );
        assert_wire::<DirectLinkNetworkPolicy>(json!("wan_only"))?;
        assert_wire::<DirectLinkNetworkPolicy>(json!("all"))?;
        assert_wire::<DirectLinkConfigView>(json!({
            "Enabled": true, "ResolverUrl": "http://127.0.0.1:8097/resolve",
            "HasAuthToken": true, "HasCustomHeaders": true, "CustomHeaderNames": ["X-Example"],
            "TimeoutMs": 3000, "DefaultCacheTtlSeconds": 300, "MaxCacheTtlSeconds": 3600,
            "NetworkPolicy": "wan_only", "EnableForDownload": true, "AllowFallback": true,
            "LibraryIds": ["10"], "PathPrefixes": ["/media"], "CacheEntryCount": 2
        }))
    }

    #[test]
    fn patch_omits_unset_fields_and_keeps_explicit_values() -> serde_json::Result<()> {
        assert_wire::<UpdateDirectLinkConfigPayload>(json!({}))?;
        assert_wire::<UpdateDirectLinkConfigPayload>(json!({
            "Enabled": false, "ResolverUrl": "http://127.0.0.1:8097/resolve",
            "ExpectedResolverOrigin": "",
            "TimeoutMs": 500, "DefaultCacheTtlSeconds": 0, "MaxCacheTtlSeconds": 0,
            "NetworkPolicy": "all", "EnableForDownload": false, "AllowFallback": false,
            "LibraryIds": [], "PathPrefixes": []
        }))
    }

    #[test]
    fn patch_accepts_secrets_and_clear_flags_without_echoing_them() -> serde_json::Result<()> {
        let patch: UpdateDirectLinkConfigPayload = from_value(json!({
            "Enabled": true, "AuthToken": "example", "ClearAuthToken": false,
            "CustomHeaders": {"X-Example": "private"}, "ClearCustomHeaders": true
        }))?;
        assert_eq!(patch.auth_token.as_deref(), Some("example"));
        assert_eq!(patch.clear_auth_token, Some(false));
        assert_eq!(
            patch.custom_headers,
            Some(HashMap::from([("X-Example".into(), "private".into())]))
        );
        assert_eq!(patch.clear_custom_headers, Some(true));
        let debug = format!("{patch:?}");
        assert!(!debug.contains("example") && !debug.contains("private"));
        assert_eq!(to_value(patch)?, json!({"Enabled": true}));
        Ok(())
    }

    #[test]
    fn patch_distinguishes_unchanged_libraries_from_an_explicit_clear() -> serde_json::Result<()> {
        for input in [json!({}), json!({"LibraryIds": null})] {
            let patch: UpdateDirectLinkConfigPayload = from_value(input)?;
            assert_eq!(patch.library_ids, None);
            assert_eq!(to_value(patch)?, json!({}));
        }
        let clear: UpdateDirectLinkConfigPayload = from_value(json!({"LibraryIds": []}))?;
        assert_eq!(clear.library_ids, Some(vec![]));
        Ok(())
    }

    #[test]
    fn patch_normalizes_single_and_mixed_library_ids() -> serde_json::Result<()> {
        for (input, expected) in [
            (json!("10"), json!(["10"])),
            (json!(11), json!(["11"])),
            (json!([12, "13"]), json!(["12", "13"])),
        ] {
            let patch: UpdateDirectLinkConfigPayload = from_value(json!({"LibraryIds": input}))?;
            assert_eq!(to_value(patch)?, json!({"LibraryIds": expected}));
        }
        for invalid in [json!(1.5), json!([true]), json!([null])] {
            let input = json!({"LibraryIds": invalid});
            assert!(from_value::<UpdateDirectLinkConfigPayload>(input).is_err());
        }
        Ok(())
    }

    #[test]
    fn test_request_accepts_an_item_or_an_ad_hoc_path() -> serde_json::Result<()> {
        assert_wire::<DirectLinkTestRequest>(json!({"ItemId": "42", "RequestType": "stream"}))?;
        assert_wire::<DirectLinkTestRequest>(json!({
            "Path": "/media/film.mkv", "RequestType": "download"
        }))?;
        let request: DirectLinkTestRequest = from_value(json!({"ItemId": 42}))?;
        assert_eq!(to_value(request)?, json!({"ItemId": "42"}));
        assert!(from_value::<DirectLinkTestRequest>(json!({"ItemId": 1.5})).is_err());
        Ok(())
    }

    #[test]
    fn test_results_and_logs_omit_unavailable_details() -> serde_json::Result<()> {
        assert_wire::<DirectLinkTestResult>(json!({
            "Ok": true, "Outcome": "redirected", "TargetHost": "https://cdn.example.com",
            "TtlSeconds": 600, "LatencyMs": 9
        }))?;
        assert_wire::<DirectLinkTestResult>(json!({
            "Ok": false, "Outcome": "error", "LatencyMs": 500, "Error": "Timeout"
        }))?;
        assert_wire::<Vec<DirectLinkLogEntry>>(json!([{
            "Timestamp": "2026-12-24T10:00:00Z", "RequestType": "stream", "ItemId": "42",
            "ItemName": "Film", "Path": "/media/film.mkv", "Username": "ada",
            "ClientIp": "203.0.113.10", "IsLan": false, "Outcome": "redirected",
            "TargetHost": "https://cdn.example.com", "LatencyMs": 9
        }, {
            "Timestamp": "2026-12-24T09:00:00Z", "RequestType": "download",
            "Path": "/media/film.mkv", "Username": "ada", "IsLan": true,
            "Outcome": "fallback_blocked", "LatencyMs": 5, "Error": "Fallback disabled"
        }]))?;
        assert_wire::<DirectLinkCacheClearResult>(json!({"ClearedEntries": 2}))
    }
}
