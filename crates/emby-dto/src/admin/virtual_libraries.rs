//! Administrative DTOs for dynamic virtual smart libraries.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum VirtualLibraryModeDto {
    #[default]
    Rules,
    TasteRecommend,
    ExternalList,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum VirtualResolutionFilterDto {
    #[default]
    #[serde(rename = "any")]
    Any,
    #[serde(rename = "4k")]
    Uhd4k,
    #[serde(rename = "hd")]
    Hd,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum VirtualHdrFilterDto {
    #[default]
    Any,
    Hdr,
    DolbyVision,
    Hdr10,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum VirtualWatchedFilterDto {
    #[default]
    Any,
    Unplayed,
    Played,
    Favorite,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum VirtualRandomPickEveryDto {
    #[default]
    None,
    Day,
    Week,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct VirtualLibraryConfigDto {
    pub mode: VirtualLibraryModeDto,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub source_library_ids: Vec<String>,
    pub genres: Vec<String>,
    pub exclude_genres: Vec<String>,
    pub tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub min_year: Option<i32>,
    pub max_year: Option<i32>,
    pub min_community_rating: Option<f32>,
    pub max_community_rating: Option<f32>,
    pub min_runtime_minutes: Option<i32>,
    pub max_runtime_minutes: Option<i32>,
    pub production_locations: Vec<String>,
    pub studios: Vec<String>,
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub external_ids: Vec<String>,
    pub resolution: VirtualResolutionFilterDto,
    pub hdr_mode: VirtualHdrFilterDto,
    pub added_within_days: Option<i32>,
    pub watched_filter: VirtualWatchedFilterDto,
    pub taste_seed_days: i32,
    pub default_sort_by: String,
    pub default_sort_order: String,
    pub random_pick_every: VirtualRandomPickEveryDto,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | null"))]
    pub max_items: Option<i64>,
    #[serde(default, deserialize_with = "super::deserialize_media_id_vec")]
    pub pinned_item_ids: Vec<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_media_id_str")]
    pub external_list_id: Option<String>,
}

impl Default for VirtualLibraryConfigDto {
    fn default() -> Self {
        Self {
            mode: VirtualLibraryModeDto::Rules,
            source_library_ids: Vec::new(),
            genres: Vec::new(),
            exclude_genres: Vec::new(),
            tags: Vec::new(),
            exclude_tags: Vec::new(),
            min_year: None,
            max_year: None,
            min_community_rating: None,
            max_community_rating: None,
            min_runtime_minutes: None,
            max_runtime_minutes: None,
            production_locations: Vec::new(),
            studios: Vec::new(),
            people: Vec::new(),
            external_ids: Vec::new(),
            resolution: VirtualResolutionFilterDto::Any,
            hdr_mode: VirtualHdrFilterDto::Any,
            added_within_days: None,
            watched_filter: VirtualWatchedFilterDto::Any,
            taste_seed_days: 90,
            default_sort_by: "CommunityRating".into(),
            default_sort_order: "Descending".into(),
            random_pick_every: VirtualRandomPickEveryDto::None,
            max_items: None,
            pinned_item_ids: Vec::new(),
            external_list_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum VirtualOutputModeDto {
    #[default]
    VirtualLibrary,
    Collection,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryDto {
    pub id: String,
    pub name: String,
    pub collection_type: String,
    #[serde(default)]
    pub output_mode: VirtualOutputModeDto,
    pub primary_image_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub overview: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub matched_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub last_synced_at: Option<String>,
    pub config: VirtualLibraryConfigDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryListResponse {
    pub items: Vec<VirtualLibraryDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct UpsertVirtualLibraryRequest {
    pub name: String,
    pub collection_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub output_mode: Option<VirtualOutputModeDto>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub overview: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_opt_media_id_str")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub adopt_collection_id: Option<String>,
    #[serde(default)]
    pub config: VirtualLibraryConfigDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct SmartCollectionSyncResponse {
    pub item: VirtualLibraryDto,
    pub synced_items: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct VirtualLibraryPreviewRequest {
    pub collection_type: String,
    pub config: VirtualLibraryConfigDto,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number | null"))]
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryPreviewItem {
    pub id: String,
    pub name: String,
    #[serde(rename = "Type")]
    pub r#type: String,
    pub production_year: Option<i32>,
    pub community_rating: Option<f32>,
    pub run_time_minutes: Option<i32>,
    pub primary_image_tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryPreviewResponse {
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub total_record_count: i64,
    pub items: Vec<VirtualLibraryPreviewItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryTemplateDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub collection_type: String,
    pub config: VirtualLibraryConfigDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct VirtualLibraryTemplatesResponse {
    pub items: Vec<VirtualLibraryTemplateDto>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn config_defaults_and_id_lists_normalize_numeric_inputs() -> serde_json::Result<()> {
        let defaults = json!({
            "Mode": "rules",
            "SourceLibraryIds": [],
            "Genres": [],
            "ExcludeGenres": [],
            "Tags": [],
            "ExcludeTags": [],
            "MinYear": null,
            "MaxYear": null,
            "MinCommunityRating": null,
            "MaxCommunityRating": null,
            "MinRuntimeMinutes": null,
            "MaxRuntimeMinutes": null,
            "ProductionLocations": [],
            "Studios": [],
            "People": [],
            "ExternalIds": [],
            "Resolution": "any",
            "HdrMode": "any",
            "AddedWithinDays": null,
            "WatchedFilter": "any",
            "TasteSeedDays": 90,
            "DefaultSortBy": "CommunityRating",
            "DefaultSortOrder": "Descending",
            "RandomPickEvery": "none",
            "MaxItems": null,
            "PinnedItemIds": [],
            "ExternalListId": null
        });
        let parsed: VirtualLibraryConfigDto = from_value(json!({}))?;
        assert_eq!(to_value(parsed)?, defaults);

        let mixed_ids: VirtualLibraryConfigDto = from_value(json!({
            "Mode": "taste_recommend",
            "SourceLibraryIds": [10, "11"],
            "Resolution": "4k",
            "HdrMode": "dolby_vision",
            "WatchedFilter": "unplayed",
            "RandomPickEvery": "day",
            "PinnedItemIds": [20, "21"]
        }))?;
        assert_eq!(mixed_ids.source_library_ids, vec!["10", "11"]);
        assert_eq!(mixed_ids.pinned_item_ids, vec!["20", "21"]);
        assert_eq!(mixed_ids.resolution, VirtualResolutionFilterDto::Uhd4k);
        assert_eq!(mixed_ids.hdr_mode, VirtualHdrFilterDto::DolbyVision);

        let external: VirtualLibraryConfigDto = from_value(json!({
            "Mode": "external_list",
            "ExternalListId": 77
        }))?;
        assert_eq!(external.mode, VirtualLibraryModeDto::ExternalList);
        assert_eq!(external.external_list_id.as_deref(), Some("77"));
        Ok(())
    }

    #[test]
    fn preview_and_list_wire_shapes_round_trip() -> serde_json::Result<()> {
        assert_wire::<VirtualLibraryPreviewResponse>(json!({
            "TotalRecordCount": 1,
            "Items": [{
                "Id": "42",
                "Name": "Example Movie",
                "Type": "Movie",
                "ProductionYear": 2024,
                "CommunityRating": 8.5,
                "RunTimeMinutes": 105,
                "PrimaryImageTag": "tag123"
            }]
        }))?;
        assert_wire::<VirtualLibraryTemplatesResponse>(json!({
            "Items": [{
                "Id": "short_high_rated_movies",
                "Name": "两小时内的高分电影",
                "Description": "精选",
                "CollectionType": "movies",
                "Config": to_value(VirtualLibraryConfigDto::default())?
            }]
        }))?;

        let omitted: UpsertVirtualLibraryRequest = from_value(json!({
            "Name": "智能合集",
            "CollectionType": "movies"
        }))?;
        assert_eq!(omitted.output_mode, None);

        let explicit_null: UpsertVirtualLibraryRequest = from_value(json!({
            "Name": "智能合集",
            "CollectionType": "movies",
            "OutputMode": null
        }))?;
        assert_eq!(explicit_null.output_mode, None);

        let explicit_col: UpsertVirtualLibraryRequest = from_value(json!({
            "Name": "智能合集",
            "CollectionType": "movies",
            "OutputMode": "collection"
        }))?;
        assert_eq!(
            explicit_col.output_mode,
            Some(VirtualOutputModeDto::Collection)
        );
        Ok(())
    }
}
