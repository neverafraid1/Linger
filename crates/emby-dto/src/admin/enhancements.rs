//! Global and per-library settings, search rebuild and catch-up refresh.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MediaInfoPersistMode {
    // Do not write `-mediainfo.json` files.
    #[default]
    Off,
    // Mirror `-mediainfo.json` under `{data_dir}/mediainfo/...` (safe for read-only media mounts).
    Central,
    // Write `<stem>-mediainfo.json` beside each media or `.strm` file for StrmAssistant / Symedia.
    Alongside,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct EnhancementGlobalConfig {
    // 全局后台媒体信息探测最大并发数 (1..=16)
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub media_info_concurrency: usize,
    // 全局后台元数据刮削最大并发数 (1..=16)
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub metadata_scrape_concurrency: usize,
    // 全局片头片尾/缩略图 FFmpeg 最大并发数 (1..=4)
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub marker_detection_concurrency: usize,
    // 入库扫描时是否允许主动探测远程 STRM 媒体信息（受并发与间隔限流保护，默认关闭）
    pub extract_remote_strm_media_info: bool,
    // 远程 STRM 探测最小请求间隔（毫秒，0..=60000，防网盘风控）
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub remote_strm_probe_interval_ms: u64,
    // 优先读取旁路或集中目录中的 `-mediainfo.json` 缓存（免重复探测）
    pub prefer_strm_mediainfo_sidecar: bool,
    // 探测成功后是否将媒体信息持久化为 `-mediainfo.json`（默认关闭）
    pub persist_media_info_mode: MediaInfoPersistMode,
    // 启用中文拼音全拼、首字母缩写及简繁混搜（默认开启）
    pub enable_chinese_search: bool,
    // 启用中文按拼音首字母排序与客户端 A–Z 索引条定位（默认开启）
    pub enable_pinyin_sort: bool,
    // 启用近期连载剧集定时追更元数据刷新（默认关闭）
    pub enable_episode_catch_up: bool,
    // 追更刷新回溯天数（最近入库或播出的单集，范围 1..=90，默认 14）
    pub episode_catch_up_lookback_days: u32,
    // 媒体库首选中文时，自动尝试补全不含中文字符的单集标题（默认开启）
    pub episode_catch_up_refresh_non_chinese_titles: bool,
}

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

impl EnhancementGlobalConfig {
    pub fn sanitized(mut self) -> Self {
        self.media_info_concurrency = self.media_info_concurrency.clamp(1, 16);
        self.metadata_scrape_concurrency = self.metadata_scrape_concurrency.clamp(1, 16);
        self.marker_detection_concurrency = self.marker_detection_concurrency.clamp(1, 4);
        self.remote_strm_probe_interval_ms = self.remote_strm_probe_interval_ms.min(60_000);
        self.episode_catch_up_lookback_days = self.episode_catch_up_lookback_days.clamp(1, 90);
        self
    }

    pub fn from_json_str(raw: &str) -> Self {
        serde_json::from_str::<Self>(raw)
            .unwrap_or_default()
            .sanitized()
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

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateEnhancementsRequest {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub global: Option<EnhancementGlobalConfig>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub libraries: Option<Vec<LibraryEnhancementPatch>>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct LibraryEnhancementPatch {
    #[serde(deserialize_with = "deserialize_id_string")]
    pub id: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub extract_media_info: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub refresh_metadata: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub marker_detection: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub marker_detection_on_scan: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub chapter_image_extraction: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub chapter_image_extraction_on_scan: Option<bool>,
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
