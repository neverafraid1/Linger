//! Administrative DTOs for the library and collection cover generator.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{default_true, deserialize_media_id_vec, deserialize_opt_media_id_vec};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverTemplateDto {
    #[default]
    DiagonalCollage,
    LayeredFan,
    HeroBackdrop,
    GridCollage,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum CoverAspectRatioDto {
    #[default]
    #[serde(rename = "landscape_16x9", alias = "landscape16x9", alias = "16:9")]
    Landscape16x9,
    #[serde(rename = "portrait_2x3", alias = "portrait2x3", alias = "2:3")]
    Portrait2x3,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverSelectionModeDto {
    #[default]
    TopRated,
    RecentlyAdded,
    Random,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverColorModeDto {
    #[default]
    AutoPalette,
    Custom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverFontScaleDto {
    Compact,
    #[default]
    Standard,
    Large,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverImageFormatDto {
    #[default]
    Jpeg,
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverTargetKindDto {
    Library,
    Collection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum CoverBatchItemStatusDto {
    Generated,
    SkippedManual,
    SkippedExcluded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverFontInfoDto {
    pub id: String,
    pub name: String,
    pub is_custom: bool,
    pub is_latin_only: bool,
    pub available: bool,
    pub file_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverTargetConfigDto {
    pub template: Option<CoverTemplateDto>,
    pub aspect_ratio: Option<CoverAspectRatioDto>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub font: Option<String>,
    pub english_font: Option<String>,
    pub font_scale: Option<CoverFontScaleDto>,
    pub selection_mode: Option<CoverSelectionModeDto>,
    pub color_mode: Option<CoverColorModeDto>,
    pub bg_color: Option<String>,
    #[serde(default, deserialize_with = "deserialize_media_id_vec")]
    pub pinned_item_ids: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_media_id_vec")]
    pub excluded_item_ids: Vec<String>,
    pub last_generated_tag: Option<String>,
    pub last_generated_at: Option<String>,
    pub excluded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverTargetSummaryDto {
    pub target_key: String,
    pub kind: CoverTargetKindDto,
    pub id: String,
    pub name: String,
    pub collection_type: Option<String>,
    pub is_virtual: bool,
    pub default_aspect_ratio: CoverAspectRatioDto,
    pub default_subtitle: String,
    pub has_primary_image: bool,
    pub is_generated_cover: bool,
    pub has_manual_cover: bool,
    pub current_image_tag: Option<String>,
    pub config: CoverTargetConfigDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverGeneratorConfigResponse {
    pub default_template: CoverTemplateDto,
    pub default_font: String,
    pub default_english_font: String,
    #[serde(default)]
    pub default_font_scale: CoverFontScaleDto,
    pub default_selection_mode: CoverSelectionModeDto,
    pub default_color_mode: CoverColorModeDto,
    pub default_bg_color: String,
    pub default_output_format: CoverImageFormatDto,
    pub respect_manual_covers: bool,
    pub excluded_target_keys: Vec<String>,
    pub fonts: Vec<CoverFontInfoDto>,
    pub targets: Vec<CoverTargetSummaryDto>,
}

/// Per-target configuration patch. Nullable fields use double-option semantics
/// so omitted keys preserve existing overrides while explicit `null` clears them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverTargetConfigPatchDto {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(optional = nullable, as = "Option<CoverTemplateDto>")
    )]
    pub template: Option<Option<CoverTemplateDto>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(optional = nullable, as = "Option<CoverAspectRatioDto>")
    )]
    pub aspect_ratio: Option<Option<CoverAspectRatioDto>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable, as = "Option<String>"))]
    pub title: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable, as = "Option<String>"))]
    pub subtitle: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable, as = "Option<String>"))]
    pub font: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable, as = "Option<String>"))]
    pub english_font: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(optional = nullable, as = "Option<CoverFontScaleDto>")
    )]
    pub font_scale: Option<Option<CoverFontScaleDto>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(optional = nullable, as = "Option<CoverSelectionModeDto>")
    )]
    pub selection_mode: Option<Option<CoverSelectionModeDto>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(optional = nullable, as = "Option<CoverColorModeDto>")
    )]
    pub color_mode: Option<Option<CoverColorModeDto>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable, as = "Option<String>"))]
    pub bg_color: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_media_id_vec"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub pinned_item_ids: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_media_id_vec"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub excluded_item_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub excluded: Option<bool>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdateCoverGeneratorConfigRequest {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_template: Option<CoverTemplateDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_english_font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_font_scale: Option<CoverFontScaleDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_selection_mode: Option<CoverSelectionModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_color_mode: Option<CoverColorModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_bg_color: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub default_output_format: Option<CoverImageFormatDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub respect_manual_covers: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub excluded_target_keys: Option<Vec<String>>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub targets: Option<BTreeMap<String, CoverTargetConfigPatchDto>>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverPreviewRequest {
    pub target_key: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub template: Option<CoverTemplateDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub aspect_ratio: Option<CoverAspectRatioDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub title: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub subtitle: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub english_font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub font_scale: Option<CoverFontScaleDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub selection_mode: Option<CoverSelectionModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub color_mode: Option<CoverColorModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub bg_color: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub output_format: Option<CoverImageFormatDto>,
    #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub pinned_item_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub excluded_item_ids: Option<Vec<String>>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | null"))]
    pub random_seed: Option<u64>,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverGenerateRequest {
    pub target_key: String,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub template: Option<CoverTemplateDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub aspect_ratio: Option<CoverAspectRatioDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub title: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub subtitle: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub english_font: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub font_scale: Option<CoverFontScaleDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub selection_mode: Option<CoverSelectionModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub color_mode: Option<CoverColorModeDto>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub bg_color: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub output_format: Option<CoverImageFormatDto>,
    #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub pinned_item_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_media_id_vec")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub excluded_item_ids: Option<Vec<String>>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | null"))]
    pub random_seed: Option<u64>,
    #[serde(default = "default_true")]
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub save_config: bool,
}

impl Default for CoverGenerateRequest {
    fn default() -> Self {
        Self {
            target_key: String::new(),
            template: None,
            aspect_ratio: None,
            title: None,
            subtitle: None,
            font: None,
            english_font: None,
            font_scale: None,
            selection_mode: None,
            color_mode: None,
            bg_color: None,
            output_format: None,
            pinned_item_ids: None,
            excluded_item_ids: None,
            random_seed: None,
            save_config: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverGenerateResponse {
    pub target_key: String,
    pub image_tag: String,
    pub width: u32,
    pub height: u32,
    pub palette_hex: String,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct CoverBatchGenerateRequest {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub target_keys: Option<Vec<String>>,
    #[cfg_attr(feature = "ts-bindings", ts(as = "Option<_>", optional))]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverBatchItemResultDto {
    pub target_key: String,
    pub name: String,
    pub status: CoverBatchItemStatusDto,
    pub image_tag: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverBatchGenerateResponse {
    pub generated: u32,
    pub skipped_manual: u32,
    pub skipped_excluded: u32,
    pub failed: u32,
    pub results: Vec<CoverBatchItemResultDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct CoverFontUploadResponse {
    pub font: CoverFontInfoDto,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::assert_wire;
    use serde_json::{from_value, json};

    #[test]
    fn wire_shapes_match_admin_ui_contract() -> serde_json::Result<()> {
        assert_wire::<CoverFontInfoDto>(json!({
            "Id": "smiley-sans",
            "Name": "得意黑 · Smiley Sans",
            "IsCustom": false,
            "IsLatinOnly": false,
            "Available": true,
            "FileName": "SmileySans-Oblique.ttf"
        }))?;

        assert_wire::<CoverGeneratorConfigResponse>(json!({
            "DefaultTemplate": "diagonal_collage",
            "DefaultFont": "smiley-sans",
            "DefaultEnglishFont": "montserrat",
            "DefaultFontScale": "standard",
            "DefaultSelectionMode": "top_rated",
            "DefaultColorMode": "auto_palette",
            "DefaultBgColor": "#182235",
            "DefaultOutputFormat": "jpeg",
            "RespectManualCovers": true,
            "ExcludedTargetKeys": ["library:9"],
            "Fonts": [{
                "Id": "custom:Brand.ttf",
                "Name": "Brand",
                "IsCustom": true,
                "IsLatinOnly": false,
                "Available": true,
                "FileName": "Brand.ttf"
            }],
            "Targets": [{
                "TargetKey": "collection:45",
                "Kind": "collection",
                "Id": "45",
                "Name": "诺兰合集",
                "CollectionType": null,
                "IsVirtual": false,
                "DefaultAspectRatio": "portrait_2x3",
                "DefaultSubtitle": "COLLECTION",
                "HasPrimaryImage": true,
                "IsGeneratedCover": true,
                "HasManualCover": false,
                "CurrentImageTag": "abc123",
                "Config": {
                    "Template": "grid_collage",
                    "AspectRatio": "portrait_2x3",
                    "Title": "诺兰合集",
                    "Subtitle": "NOLAN",
                    "Font": "smiley-sans",
                    "EnglishFont": "montserrat",
                    "FontScale": "large",
                    "SelectionMode": "top_rated",
                    "ColorMode": "custom",
                    "BgColor": "#182235",
                    "PinnedItemIds": ["101"],
                    "ExcludedItemIds": ["202"],
                    "LastGeneratedTag": "abc123",
                    "LastGeneratedAt": "2026-12-25T08:00:00Z",
                    "Excluded": false
                }
            }]
        }))?;

        assert_wire::<CoverGenerateResponse>(json!({
            "TargetKey": "library:12",
            "ImageTag": "deadbeef",
            "Width": 1920,
            "Height": 1080,
            "PaletteHex": "#182235"
        }))?;

        assert_wire::<CoverBatchGenerateResponse>(json!({
            "Generated": 2,
            "SkippedManual": 1,
            "SkippedExcluded": 1,
            "Failed": 0,
            "Results": [{
                "TargetKey": "library:12",
                "Name": "华语电影",
                "Status": "skipped_manual",
                "ImageTag": "manual123",
                "Error": null
            }]
        }))?;

        assert_wire::<CoverFontUploadResponse>(json!({
            "Font": {
                "Id": "custom:MyFont.otf",
                "Name": "MyFont",
                "IsCustom": true,
                "IsLatinOnly": false,
                "Available": true,
                "FileName": "MyFont.otf"
            }
        }))
    }

    #[test]
    fn patch_and_request_defaults_distinguish_absent_vs_null_and_accept_aliases()
    -> serde_json::Result<()> {
        let patch: CoverTargetConfigPatchDto = from_value(json!({
            "AspectRatio": "2:3",
            "Title": null,
            "PinnedItemIds": [10, "11"],
            "Excluded": true
        }))?;
        assert_eq!(patch.template, None);
        assert_eq!(
            patch.aspect_ratio,
            Some(Some(CoverAspectRatioDto::Portrait2x3))
        );
        assert_eq!(patch.title, Some(None));
        assert_eq!(patch.subtitle, None);
        assert_eq!(patch.pinned_item_ids, Some(vec!["10".into(), "11".into()]));
        assert_eq!(patch.excluded, Some(true));

        let gen_req: CoverGenerateRequest = from_value(json!({
            "TargetKey": "library:12",
            "AspectRatio": "landscape16x9",
            "PinnedItemIds": [1, "2"],
            "RandomSeed": 7
        }))?;
        assert_eq!(
            gen_req.aspect_ratio,
            Some(CoverAspectRatioDto::Landscape16x9)
        );
        assert_eq!(gen_req.pinned_item_ids, Some(vec!["1".into(), "2".into()]));
        assert_eq!(gen_req.random_seed, Some(7));
        assert!(gen_req.save_config);
        Ok(())
    }
}
