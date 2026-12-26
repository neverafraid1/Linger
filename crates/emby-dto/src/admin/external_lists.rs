//! Administrative DTOs for external lists (MDBList & TMDB List), full chart
//! virtual libraries, and synced collection BoxSets.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ExternalListProviderDto {
    #[default]
    Mdblist,
    TmdbList,
    TraktList,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ExternalListOutputModeDto {
    #[default]
    VirtualLibrary,
    Collection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ExternalListDto {
    pub id: String,
    pub name: String,
    pub provider: ExternalListProviderDto,
    pub source_url: String,
    pub source_list_id: String,
    pub output_mode: ExternalListOutputModeDto,
    pub target_library_id: Option<String>,
    pub target_collection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub overview: Option<String>,
    pub show_missing_items: bool,
    pub collection_type: String,
    pub source_library_ids: Vec<String>,
    pub pinned_item_ids: Vec<String>,
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
    pub last_synced_at: Option<String>,
    pub last_sync_status: String,
    pub last_error: Option<String>,
    pub total_entries: i32,
    pub matched_entries: i32,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ExternalListListResponse {
    pub items: Vec<ExternalListDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CreateExternalListRequest {
    pub name: String,
    pub provider: ExternalListProviderDto,
    pub source_url: String,
    pub source_list_id: String,
    pub output_mode: ExternalListOutputModeDto,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub overview: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_media_id_str")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub adopt_collection_id: Option<String>,
    pub show_missing_items: bool,
    pub collection_type: String,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub source_library_ids: Vec<String>,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub pinned_item_ids: Vec<String>,
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
    pub sync_now: bool,
}

impl Default for CreateExternalListRequest {
    fn default() -> Self {
        Self {
            name: String::new(),
            provider: ExternalListProviderDto::Mdblist,
            source_url: String::new(),
            source_list_id: String::new(),
            output_mode: ExternalListOutputModeDto::VirtualLibrary,
            overview: None,
            adopt_collection_id: None,
            show_missing_items: false,
            collection_type: "mixed".into(),
            source_library_ids: Vec::new(),
            pinned_item_ids: Vec::new(),
            max_items: None,
            auto_refresh_hours: 24,
            enabled: true,
            sync_now: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateExternalListRequest {
    pub name: String,
    pub provider: ExternalListProviderDto,
    pub source_url: String,
    pub source_list_id: String,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub overview: Option<String>,
    pub show_missing_items: bool,
    pub collection_type: String,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub source_library_ids: Vec<String>,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub pinned_item_ids: Vec<String>,
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
}

impl Default for UpdateExternalListRequest {
    fn default() -> Self {
        Self {
            name: String::new(),
            provider: ExternalListProviderDto::Mdblist,
            source_url: String::new(),
            source_list_id: String::new(),
            overview: None,
            show_missing_items: false,
            collection_type: "mixed".into(),
            source_library_ids: Vec::new(),
            pinned_item_ids: Vec::new(),
            max_items: None,
            auto_refresh_hours: 24,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ExternalListSyncResponse {
    pub list: ExternalListDto,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_entries: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub matched_entries: usize,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | null"))]
    pub synced_collection_items: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ExternalListPresetDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub provider: ExternalListProviderDto,
    pub source_url: String,
    pub source_list_id: String,
    pub collection_type: String,
    pub show_missing_items: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct ExternalListPresetsResponse {
    pub items: Vec<ExternalListPresetDto>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn create_and_update_defaults_and_id_lists_normalize_numeric_inputs() -> serde_json::Result<()>
    {
        let create_defaults: CreateExternalListRequest = from_value(json!({}))?;
        assert_eq!(create_defaults.provider, ExternalListProviderDto::Mdblist);
        assert_eq!(
            create_defaults.output_mode,
            ExternalListOutputModeDto::VirtualLibrary
        );
        assert_eq!(create_defaults.collection_type, "mixed");
        assert_eq!(create_defaults.auto_refresh_hours, 24);
        assert!(create_defaults.enabled);
        assert!(!create_defaults.sync_now);
        assert!(!create_defaults.show_missing_items);

        let create_mixed: CreateExternalListRequest = from_value(json!({
            "Name": "Top Movies",
            "Provider": "tmdb_list",
            "SourceListId": "8251",
            "OutputMode": "collection",
            "ShowMissingItems": true,
            "SourceLibraryIds": [10, "11"],
            "PinnedItemIds": [20, "21"],
            "SyncNow": true
        }))?;
        assert_eq!(create_mixed.provider, ExternalListProviderDto::TmdbList);
        assert_eq!(
            create_mixed.output_mode,
            ExternalListOutputModeDto::Collection
        );
        assert_eq!(create_mixed.source_library_ids, vec!["10", "11"]);
        assert_eq!(create_mixed.pinned_item_ids, vec!["20", "21"]);
        assert!(create_mixed.sync_now);

        let update_defaults: UpdateExternalListRequest = from_value(json!({}))?;
        assert_eq!(update_defaults.collection_type, "mixed");
        assert_eq!(update_defaults.auto_refresh_hours, 24);
        assert!(update_defaults.enabled);
        Ok(())
    }

    #[test]
    fn external_list_wire_shapes_round_trip() -> serde_json::Result<()> {
        let list_json = json!({
            "Id": "1",
            "Name": "IMDb Top 250",
            "Provider": "mdblist",
            "SourceUrl": "https://mdblist.com/lists/example/top-250/json",
            "SourceListId": "",
            "OutputMode": "virtual_library",
            "TargetLibraryId": "42",
            "TargetCollectionId": null,
            "ShowMissingItems": true,
            "CollectionType": "movies",
            "SourceLibraryIds": ["10"],
            "PinnedItemIds": ["100"],
            "MaxItems": 250,
            "AutoRefreshHours": 24,
            "Enabled": true,
            "LastSyncedAt": "2026-12-25T06:00:00.0000000Z",
            "LastSyncStatus": "ok",
            "LastError": null,
            "TotalEntries": 250,
            "MatchedEntries": 120,
            "CreatedAt": "2026-12-25T05:00:00.0000000Z"
        });
        assert_wire::<ExternalListDto>(list_json.clone())?;
        assert_wire::<ExternalListListResponse>(json!({ "Items": [list_json.clone()] }))?;
        assert_wire::<ExternalListSyncResponse>(json!({
            "List": list_json,
            "TotalEntries": 250,
            "MatchedEntries": 120,
            "SyncedCollectionItems": null
        }))?;
        assert_wire::<ExternalListPresetsResponse>(json!({
            "Items": [{
                "Id": "imdb_top_250",
                "Name": "IMDb Top 250",
                "Description": "Top rated movies",
                "Provider": "mdblist",
                "SourceUrl": "https://mdblist.com/lists/example/top-250/json",
                "SourceListId": "",
                "CollectionType": "movies",
                "ShowMissingItems": true
            }]
        }))?;
        let req = CreateExternalListRequest::default();
        assert_eq!(to_value(req)?["AutoRefreshHours"], 24);
        Ok(())
    }
}
