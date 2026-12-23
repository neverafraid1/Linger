//! Global and per-library settings, search rebuild and catch-up refresh.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MediaInfoPersistMode {
    #[default]
    Off,
    Central,
    Alongside,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct EnhancementGlobalConfig {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub media_info_concurrency: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub metadata_scrape_concurrency: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub marker_detection_concurrency: usize,
    pub extract_remote_strm_media_info: bool,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub remote_strm_probe_interval_ms: u64,
    pub prefer_strm_mediainfo_sidecar: bool,
    pub persist_media_info_mode: MediaInfoPersistMode,
    pub enable_chinese_search: bool,
    pub enable_pinyin_sort: bool,
    pub enable_episode_catch_up: bool,
    pub episode_catch_up_lookback_days: u32,
    pub episode_catch_up_refresh_non_chinese_titles: bool,
}

// Keep partial Global updates consistent with emby_core::state::EnhancementConfig.
impl Default for EnhancementGlobalConfig {
    fn default() -> Self {
        Self {
            media_info_concurrency: 2,
            metadata_scrape_concurrency: 3,
            marker_detection_concurrency: 1,
            extract_remote_strm_media_info: false,
            remote_strm_probe_interval_ms: 1000,
            prefer_strm_mediainfo_sidecar: true,
            persist_media_info_mode: MediaInfoPersistMode::Off,
            enable_chinese_search: true,
            enable_pinyin_sort: true,
            enable_episode_catch_up: false,
            episode_catch_up_lookback_days: 14,
            episode_catch_up_refresh_non_chinese_titles: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct LibraryEnhancementEntry {
    pub id: String,
    pub name: String,
    pub collection_type: String,
    pub extract_media_info: bool,
    pub refresh_metadata: bool,
    pub marker_detection: bool,
    pub marker_detection_on_scan: bool,
    pub chapter_image_extraction: bool,
    pub chapter_image_extraction_on_scan: bool,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub thumbnail_interval_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct EnhancementsPayload {
    pub global: EnhancementGlobalConfig,
    pub libraries: Vec<LibraryEnhancementEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateEnhancementsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub global: Option<EnhancementGlobalConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub libraries: Option<Vec<LibraryEnhancementPatch>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct LibraryEnhancementPatch {
    #[serde(deserialize_with = "deserialize_id_string")]
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub extract_media_info: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub refresh_metadata: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub marker_detection: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub marker_detection_on_scan: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub chapter_image_extraction: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub chapter_image_extraction_on_scan: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | null"))]
    pub thumbnail_interval_seconds: Option<i64>,
}

fn deserialize_id_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected string or numeric library ID, got {other}"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct BackgroundTriggerResponse {
    pub started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn global_defaults_and_library_flags_match_get() -> serde_json::Result<()> {
        let defaults = json!({
            "MediaInfoConcurrency": 2, "MetadataScrapeConcurrency": 3,
            "MarkerDetectionConcurrency": 1, "ExtractRemoteStrmMediaInfo": false,
            "RemoteStrmProbeIntervalMs": 1000, "PreferStrmMediainfoSidecar": true,
            "PersistMediaInfoMode": "off", "EnableChineseSearch": true,
            "EnablePinyinSort": true, "EnableEpisodeCatchUp": false,
            "EpisodeCatchUpLookbackDays": 14, "EpisodeCatchUpRefreshNonChineseTitles": true
        });
        let global: EnhancementGlobalConfig = from_value(json!({}))?;
        assert_eq!(to_value(global)?, defaults);
        assert_wire::<EnhancementsPayload>(json!({
            "Global": defaults,
            "Libraries": [{
                "Id": "10", "Name": "TV", "CollectionType": "tvshows",
                "ExtractMediaInfo": true, "RefreshMetadata": false, "MarkerDetection": true,
                "MarkerDetectionOnScan": false, "ChapterImageExtraction": true,
                "ChapterImageExtractionOnScan": false, "ThumbnailIntervalSeconds": -1
            }]
        }))
    }

    #[test]
    fn sparse_patches_normalize_ids_and_triggers_omit_absent_reasons() -> serde_json::Result<()> {
        let patch: UpdateEnhancementsRequest = from_value(json!({
            "Libraries": [{"Id": 10, "ThumbnailIntervalSeconds": 10, "RefreshMetadata": false}]
        }))?;
        assert_eq!(
            to_value(patch)?,
            json!({
                "Libraries": [{
                    "Id": "10", "ThumbnailIntervalSeconds": 10, "RefreshMetadata": false
                }]
            })
        );
        assert!(from_value::<LibraryEnhancementPatch>(json!({"Id": false})).is_err());
        assert_wire::<UpdateEnhancementsRequest>(json!({}))?;
        assert_wire::<MediaInfoPersistMode>(json!("central"))?;
        assert_wire::<MediaInfoPersistMode>(json!("alongside"))?;
        assert_wire::<BackgroundTriggerResponse>(json!({"Started": true}))?;
        assert_wire::<BackgroundTriggerResponse>(json!({
            "Started": false, "Reason": "AlreadyRunning"
        }))
    }
}
