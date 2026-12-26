use super::*;

pub fn template_to_dto(value: CoverTemplate) -> CoverTemplateDto {
    match value {
        CoverTemplate::DiagonalCollage => CoverTemplateDto::DiagonalCollage,
        CoverTemplate::LayeredFan => CoverTemplateDto::LayeredFan,
        CoverTemplate::HeroBackdrop => CoverTemplateDto::HeroBackdrop,
        CoverTemplate::GridCollage => CoverTemplateDto::GridCollage,
    }
}

pub fn template_from_dto(value: CoverTemplateDto) -> CoverTemplate {
    match value {
        CoverTemplateDto::DiagonalCollage => CoverTemplate::DiagonalCollage,
        CoverTemplateDto::LayeredFan => CoverTemplate::LayeredFan,
        CoverTemplateDto::HeroBackdrop => CoverTemplate::HeroBackdrop,
        CoverTemplateDto::GridCollage => CoverTemplate::GridCollage,
    }
}

pub fn aspect_ratio_to_dto(value: CoverAspectRatio) -> CoverAspectRatioDto {
    match value {
        CoverAspectRatio::Landscape16x9 => CoverAspectRatioDto::Landscape16x9,
        CoverAspectRatio::Portrait2x3 => CoverAspectRatioDto::Portrait2x3,
    }
}

pub fn aspect_ratio_from_dto(value: CoverAspectRatioDto) -> CoverAspectRatio {
    match value {
        CoverAspectRatioDto::Landscape16x9 => CoverAspectRatio::Landscape16x9,
        CoverAspectRatioDto::Portrait2x3 => CoverAspectRatio::Portrait2x3,
    }
}

pub fn selection_mode_to_dto(value: CoverSelectionMode) -> CoverSelectionModeDto {
    match value {
        CoverSelectionMode::TopRated => CoverSelectionModeDto::TopRated,
        CoverSelectionMode::RecentlyAdded => CoverSelectionModeDto::RecentlyAdded,
        CoverSelectionMode::Random => CoverSelectionModeDto::Random,
    }
}

pub fn selection_mode_from_dto(value: CoverSelectionModeDto) -> CoverSelectionMode {
    match value {
        CoverSelectionModeDto::TopRated => CoverSelectionMode::TopRated,
        CoverSelectionModeDto::RecentlyAdded => CoverSelectionMode::RecentlyAdded,
        CoverSelectionModeDto::Random => CoverSelectionMode::Random,
    }
}

pub fn color_mode_to_dto(value: CoverColorMode) -> CoverColorModeDto {
    match value {
        CoverColorMode::AutoPalette => CoverColorModeDto::AutoPalette,
        CoverColorMode::Custom => CoverColorModeDto::Custom,
    }
}

pub fn color_mode_from_dto(value: CoverColorModeDto) -> CoverColorMode {
    match value {
        CoverColorModeDto::AutoPalette => CoverColorMode::AutoPalette,
        CoverColorModeDto::Custom => CoverColorMode::Custom,
    }
}

pub fn font_scale_to_dto(value: CoverFontScale) -> CoverFontScaleDto {
    match value {
        CoverFontScale::Compact => CoverFontScaleDto::Compact,
        CoverFontScale::Standard => CoverFontScaleDto::Standard,
        CoverFontScale::Large => CoverFontScaleDto::Large,
    }
}

pub fn font_scale_from_dto(value: CoverFontScaleDto) -> CoverFontScale {
    match value {
        CoverFontScaleDto::Compact => CoverFontScale::Compact,
        CoverFontScaleDto::Standard => CoverFontScale::Standard,
        CoverFontScaleDto::Large => CoverFontScale::Large,
    }
}

pub fn image_format_to_dto(value: CoverImageFormat) -> CoverImageFormatDto {
    match value {
        CoverImageFormat::Jpeg => CoverImageFormatDto::Jpeg,
        CoverImageFormat::Webp => CoverImageFormatDto::Webp,
    }
}

pub fn image_format_from_dto(value: CoverImageFormatDto) -> CoverImageFormat {
    match value {
        CoverImageFormatDto::Jpeg => CoverImageFormat::Jpeg,
        CoverImageFormatDto::Webp => CoverImageFormat::Webp,
    }
}

pub fn target_kind_to_dto(value: CoverTargetKind) -> CoverTargetKindDto {
    match value {
        CoverTargetKind::Library => CoverTargetKindDto::Library,
        CoverTargetKind::Collection => CoverTargetKindDto::Collection,
    }
}

pub fn font_info_to_dto(info: CoverFontInfo) -> CoverFontInfoDto {
    CoverFontInfoDto {
        id: info.id,
        name: info.name,
        is_custom: !info.builtin,
        is_latin_only: !info.supports_cjk,
        available: info.available,
        file_name: (!info.file_name.is_empty()).then_some(info.file_name),
    }
}

pub fn target_config_to_dto(cfg: CoverTargetConfig) -> CoverTargetConfigDto {
    CoverTargetConfigDto {
        template: cfg.template.map(template_to_dto),
        aspect_ratio: cfg.aspect_ratio.map(aspect_ratio_to_dto),
        title: cfg.title,
        subtitle: cfg.subtitle,
        font: cfg.font,
        english_font: cfg.english_font,
        font_scale: cfg.font_scale.map(font_scale_to_dto),
        selection_mode: cfg.selection_mode.map(selection_mode_to_dto),
        color_mode: cfg.color_mode.map(color_mode_to_dto),
        bg_color: cfg.bg_color,
        pinned_item_ids: cfg
            .pinned_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        excluded_item_ids: cfg
            .excluded_item_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        last_generated_tag: cfg.last_generated_tag,
        last_generated_at: cfg.last_generated_at,
        excluded: cfg.excluded,
    }
}

pub fn target_summary_to_dto(summary: CoverTargetSummary) -> CoverTargetSummaryDto {
    CoverTargetSummaryDto {
        target_key: summary.target_key,
        kind: target_kind_to_dto(summary.kind),
        id: summary.id.to_string(),
        name: summary.name,
        collection_type: summary.collection_type,
        is_virtual: summary.is_virtual,
        default_aspect_ratio: aspect_ratio_to_dto(summary.default_aspect_ratio),
        default_subtitle: summary.default_subtitle,
        has_primary_image: summary.has_primary_image,
        is_generated_cover: summary.is_generated_cover,
        has_manual_cover: summary.has_manual_cover,
        current_image_tag: summary.current_image_tag,
        config: target_config_to_dto(summary.config),
    }
}

pub fn build_config_response(
    cfg: &CoverGeneratorConfig,
    targets: Vec<CoverTargetSummary>,
    fonts: Vec<CoverFontInfo>,
) -> CoverGeneratorConfigResponse {
    CoverGeneratorConfigResponse {
        default_template: template_to_dto(cfg.default_template),
        default_font: cfg.default_font.clone(),
        default_english_font: cfg.default_english_font.clone(),
        default_font_scale: font_scale_to_dto(cfg.default_font_scale),
        default_selection_mode: selection_mode_to_dto(cfg.default_selection_mode),
        default_color_mode: color_mode_to_dto(cfg.default_color_mode),
        default_bg_color: cfg.default_bg_color.clone(),
        default_output_format: image_format_to_dto(cfg.default_output_format),
        respect_manual_covers: cfg.respect_manual_covers,
        excluded_target_keys: cfg.excluded_target_keys.clone(),
        fonts: fonts.into_iter().map(font_info_to_dto).collect(),
        targets: targets.into_iter().map(target_summary_to_dto).collect(),
    }
}

pub fn preview_request_to_params(req: CoverPreviewRequest) -> AppResult<CoverOverrideParams> {
    let pinned_item_ids = req
        .pinned_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "PinnedItemIds"))
        .transpose()?;
    let excluded_item_ids = req
        .excluded_item_ids
        .as_deref()
        .map(|ids| parse_positive_item_ids(ids, "ExcludedItemIds"))
        .transpose()?;
    Ok(CoverOverrideParams {
        target_key: req.target_key,
        template: req.template.map(template_from_dto),
        aspect_ratio: req.aspect_ratio.map(aspect_ratio_from_dto),
        title: req.title,
        subtitle: req.subtitle,
        font: req.font,
        english_font: req.english_font,
        font_scale: req.font_scale.map(font_scale_from_dto),
        selection_mode: req.selection_mode.map(selection_mode_from_dto),
        color_mode: req.color_mode.map(color_mode_from_dto),
        bg_color: req.bg_color,
        output_format: req.output_format.map(image_format_from_dto),
        pinned_item_ids,
        excluded_item_ids,
        random_seed: req.random_seed,
    })
}

pub fn generate_request_to_params(req: CoverGenerateRequest) -> AppResult<GenerateCoverParams> {
    let preview = CoverPreviewRequest {
        target_key: req.target_key,
        template: req.template,
        aspect_ratio: req.aspect_ratio,
        title: req.title,
        subtitle: req.subtitle,
        font: req.font,
        english_font: req.english_font,
        font_scale: req.font_scale,
        selection_mode: req.selection_mode,
        color_mode: req.color_mode,
        bg_color: req.bg_color,
        output_format: req.output_format,
        pinned_item_ids: req.pinned_item_ids,
        excluded_item_ids: req.excluded_item_ids,
        random_seed: req.random_seed,
    };
    Ok(GenerateCoverParams {
        overrides: preview_request_to_params(preview)?,
        save_config: req.save_config,
    })
}

pub fn generated_outcome_to_dto(outcome: GeneratedCoverOutcome) -> CoverGenerateResponse {
    CoverGenerateResponse {
        target_key: outcome.target_key,
        image_tag: outcome.image_tag,
        width: outcome.width,
        height: outcome.height,
        palette_hex: outcome.palette_hex,
    }
}

pub fn batch_outcome_to_dto(outcome: BatchGenerateOutcome) -> CoverBatchGenerateResponse {
    let results = outcome
        .results
        .into_iter()
        .map(|item| CoverBatchItemResultDto {
            target_key: item.target_key,
            name: item.name,
            status: match item.status {
                BatchItemStatus::Generated => CoverBatchItemStatusDto::Generated,
                BatchItemStatus::SkippedManual => CoverBatchItemStatusDto::SkippedManual,
                BatchItemStatus::SkippedExcluded => CoverBatchItemStatusDto::SkippedExcluded,
                BatchItemStatus::Failed => CoverBatchItemStatusDto::Failed,
            },
            image_tag: item.image_tag,
            error: item.error,
        })
        .collect();
    CoverBatchGenerateResponse {
        generated: outcome.generated,
        skipped_manual: outcome.skipped_manual,
        skipped_excluded: outcome.skipped_excluded,
        failed: outcome.failed,
        results,
    }
}
