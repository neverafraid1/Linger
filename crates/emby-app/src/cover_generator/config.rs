use super::*;

pub async fn load_config(state: &AppState) -> AppResult<CoverGeneratorConfig> {
    let raw = emby_db::repo::settings::get(&state.db, COVER_GENERATOR_SETTING_KEY).await?;
    let Some(raw) = raw.filter(|value| !value.trim().is_empty()) else {
        return Ok(CoverGeneratorConfig::default());
    };
    match serde_json::from_str::<CoverGeneratorConfig>(&raw) {
        Ok(cfg) => Ok(cfg.normalized()),
        Err(error) => {
            warn!(
                %error,
                "Malformed cover generator configuration in server_settings; falling back to defaults"
            );
            Ok(CoverGeneratorConfig::default())
        }
    }
}

pub(super) async fn save_config(state: &AppState, cfg: &CoverGeneratorConfig) -> AppResult<()> {
    let normalized = cfg.clone().normalized();
    let serialized = serde_json::to_string(&normalized).map_err(|error| {
        AppError::InternalError(format!(
            "Failed to serialize cover generator config: {error}"
        ))
    })?;
    emby_db::repo::settings::set(&state.db, COVER_GENERATOR_SETTING_KEY, &serialized).await
}

pub async fn update_config(
    state: &AppState,
    req: UpdateCoverGeneratorConfigRequest,
) -> AppResult<CoverGeneratorConfig> {
    let _guard = config_lock().lock().await;
    let mut cfg = load_config(state).await?;
    apply_global_config_patch(&mut cfg, &req)?;

    let mut explicitly_patched_excluded: HashMap<String, bool> = HashMap::new();
    if let Some(excluded_keys) = req.excluded_target_keys {
        let canonical_keys = parse_and_dedupe_target_keys(&excluded_keys)?;
        let excluded_set: HashSet<&str> = canonical_keys.iter().map(String::as_str).collect();
        for (key, target) in &mut cfg.targets {
            target.excluded = excluded_set.contains(key.as_str());
        }
        cfg.excluded_target_keys = canonical_keys;
    }

    if let Some(targets) = req.targets {
        for (raw_key, patch) in targets {
            let (kind, id) = parse_target_key_checked(&raw_key)?;
            let canonical_key = format_cover_target_key(kind, id);
            let entry = cfg.targets.entry(canonical_key.clone()).or_default();
            let patched_excluded = apply_target_config_patch(entry, patch)?;
            if let Some(excluded) = patched_excluded {
                explicitly_patched_excluded.insert(canonical_key, excluded);
            }
        }
    }

    for (key, excluded) in explicitly_patched_excluded {
        sync_excluded_target_key(&mut cfg.excluded_target_keys, &key, excluded);
    }

    let normalized = cfg.normalized();
    save_config(state, &normalized).await?;
    Ok(normalized)
}

pub(super) fn apply_global_config_patch(
    cfg: &mut CoverGeneratorConfig,
    req: &UpdateCoverGeneratorConfigRequest,
) -> AppResult<()> {
    if let Some(template) = req.default_template {
        cfg.default_template = template_from_dto(template);
    }
    if let Some(ref font) = req.default_font {
        cfg.default_font = validate_font_id(font, "DefaultFont")?;
    }
    if let Some(ref english_font) = req.default_english_font {
        cfg.default_english_font = validate_font_id(english_font, "DefaultEnglishFont")?;
    }
    if let Some(font_scale) = req.default_font_scale {
        cfg.default_font_scale = font_scale_from_dto(font_scale);
    }
    if let Some(selection_mode) = req.default_selection_mode {
        cfg.default_selection_mode = selection_mode_from_dto(selection_mode);
    }
    if let Some(color_mode) = req.default_color_mode {
        cfg.default_color_mode = color_mode_from_dto(color_mode);
    }
    if let Some(ref bg_color) = req.default_bg_color {
        cfg.default_bg_color = validate_hex_color(bg_color, "DefaultBgColor")?;
    }
    if let Some(output_format) = req.default_output_format {
        cfg.default_output_format = image_format_from_dto(output_format);
    }
    if let Some(respect_manual_covers) = req.respect_manual_covers {
        cfg.respect_manual_covers = respect_manual_covers;
    }
    Ok(())
}

pub(super) fn apply_target_config_patch(
    entry: &mut CoverTargetConfig,
    patch: CoverTargetConfigPatchDto,
) -> AppResult<Option<bool>> {
    apply_target_style_patch(entry, &patch)?;
    apply_target_typography_patch(entry, &patch)?;
    apply_target_item_overrides_patch(entry, &patch)?;
    if let Some(excluded) = patch.excluded {
        entry.excluded = excluded;
        return Ok(Some(excluded));
    }
    Ok(None)
}

fn apply_target_style_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(template) = patch.template {
        entry.template = template.map(template_from_dto);
    }
    if let Some(aspect_ratio) = patch.aspect_ratio {
        entry.aspect_ratio = aspect_ratio.map(aspect_ratio_from_dto);
    }
    if let Some(selection_mode) = patch.selection_mode {
        entry.selection_mode = selection_mode.map(selection_mode_from_dto);
    }
    if let Some(color_mode) = patch.color_mode {
        entry.color_mode = color_mode.map(color_mode_from_dto);
    }
    if let Some(ref bg_color) = patch.bg_color {
        entry.bg_color = match bg_color {
            Some(raw) if !raw.trim().is_empty() => Some(validate_hex_color(raw, "BgColor")?),
            _ => None,
        };
    }
    Ok(())
}

fn apply_target_typography_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(ref title) = patch.title {
        entry.title = title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    if let Some(ref subtitle) = patch.subtitle {
        entry.subtitle = subtitle
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    if let Some(ref font) = patch.font {
        entry.font = match font {
            Some(raw) if !raw.trim().is_empty() => Some(validate_font_id(raw, "Font")?),
            _ => None,
        };
    }
    if let Some(ref english_font) = patch.english_font {
        entry.english_font = match english_font {
            Some(raw) if !raw.trim().is_empty() => Some(validate_font_id(raw, "EnglishFont")?),
            _ => None,
        };
    }
    if let Some(font_scale) = patch.font_scale {
        entry.font_scale = font_scale.map(font_scale_from_dto);
    }
    Ok(())
}

fn apply_target_item_overrides_patch(
    entry: &mut CoverTargetConfig,
    patch: &CoverTargetConfigPatchDto,
) -> AppResult<()> {
    if let Some(ref pinned) = patch.pinned_item_ids {
        entry.pinned_item_ids = parse_positive_item_ids(pinned, "PinnedItemIds")?;
    }
    if let Some(ref excluded_items) = patch.excluded_item_ids {
        entry.excluded_item_ids = parse_positive_item_ids(excluded_items, "ExcludedItemIds")?;
    }
    Ok(())
}

fn sync_excluded_target_key(keys: &mut Vec<String>, target_key: &str, excluded: bool) {
    keys.retain(|existing| existing != target_key);
    if excluded {
        keys.push(target_key.to_string());
    }
}
