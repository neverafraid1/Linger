//! Metadata Manager filters, item history and retry requests.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::deserialize_opt_media_id_str;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MetadataIssueFilter {
    All,
    Unmatched,
    NoMatch,
    Failed,
    MissingOverview,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MetadataScrapeStatus {
    Ok,
    NoMatch,
    Failed,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct MetadataIssueQuery {
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub issue_filter: Option<MetadataIssueFilter>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub library_id: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub item_type: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub search_term: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub genres: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub studios: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub start_index: Option<u32>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct MetadataIssueItem {
    pub id: String,
    pub library_id: String,
    pub name: String,
    #[serde(rename = "Type")]
    pub item_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub production_year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub series_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub overview: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, string>"))]
    pub image_tags: HashMap<String, String>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "Record<string, string>"))]
    pub provider_ids: HashMap<String, String>,
    pub lock_data: bool,
    pub locked_fields: Vec<String>,
    pub has_provider_id: bool,
    pub has_overview: bool,
    pub scrape_status: Option<MetadataScrapeStatus>,
    pub scrape_error: Option<String>,
    pub scrape_attempted_at: Option<DateTime<Utc>>,
    pub scrape_next_retry_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct MetadataIssuePage {
    pub items: Vec<MetadataIssueItem>,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_record_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub pending_queue_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub failed_count: i64,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub no_match_count: i64,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct MetadataRetryRequest {
    #[serde(deserialize_with = "deserialize_opt_media_id_str")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub library_id: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub issue_filter: Option<MetadataIssueFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct MetadataRetryResult {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub enqueued_count: u64,
}
