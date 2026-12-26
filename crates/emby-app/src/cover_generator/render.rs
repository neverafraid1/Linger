use super::*;

pub async fn preview_target_cover(
    state: &AppState,
    params: CoverOverrideParams,
) -> AppResult<RenderedCover> {
    let descriptor = resolve_target_descriptor(state, &params.target_key).await?;
    let cfg = load_config(state).await?;
    let overrides = params.validated()?;
    render_for_descriptor(state, &descriptor, cfg, Some(&overrides)).await
}

pub(super) async fn render_for_descriptor(
    state: &AppState,
    descriptor: &TargetDescriptor,
    mut cfg: CoverGeneratorConfig,
    overrides: Option<&CoverOverrideParams>,
) -> AppResult<RenderedCover> {
    // Changing only the title must not also change the resolved subtitle.
    if let Some(ov) = overrides {
        let entry = cfg
            .targets
            .entry(descriptor.target_key.clone())
            .or_default();
        if ov.title.is_some() && ov.subtitle.is_none() && entry.subtitle.is_none() {
            let title = entry
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(descriptor.name.trim());
            entry.subtitle = Some(default_english_subtitle_for_kind(title, descriptor.kind));
        }
        merge_override_params_into_target_config(entry, ov);
        if ov.subtitle.as_deref().is_some_and(|s| s.trim().is_empty()) {
            entry.subtitle = Some(default_english_subtitle_for_kind(
                &descriptor.name,
                descriptor.kind,
            ));
        }
        if let Some(format) = ov.output_format {
            cfg.default_output_format = format;
        }
    }
    let resolved = cfg.resolve_target(descriptor.kind, descriptor.target_id, &descriptor.name);
    let seed = overrides.and_then(|ov| ov.random_seed).unwrap_or(0);

    let permit = Arc::clone(cover_render_semaphore())
        .acquire_owned()
        .await
        .map_err(|_| AppError::InternalError("Cover render semaphore closed".into()))?;

    let (poster_limit, prefer_backdrop) =
        emby_media::cover_generator::artwork_requirements(resolved.template, resolved.aspect_ratio);
    let posters = collect_target_posters(
        state,
        descriptor,
        resolved.selection_mode,
        &resolved.pinned_item_ids,
        &resolved.excluded_item_ids,
        prefer_backdrop,
        seed,
        poster_limit,
    )
    .await?;

    let render_input = CoverRenderInput {
        template: resolved.template,
        aspect_ratio: resolved.aspect_ratio,
        title: resolved.title,
        subtitle: resolved.subtitle,
        font: resolved.font,
        english_font: resolved.english_font,
        font_scale: resolved.font_scale,
        color_mode: resolved.color_mode,
        bg_color: resolved.bg_color,
        output_format: resolved.output_format,
        posters,
        data_dir: state.config.data_dir.clone(),
    };

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        render_cover(&render_input)
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Cover render task failed: {error}")))?
    .map_err(|error| AppError::InternalError(format!("Cover render failed: {error}")))
}

impl CoverOverrideParams {
    fn validated(mut self) -> AppResult<Self> {
        self.bg_color = self
            .bg_color
            .as_deref()
            .map(|v| validate_hex_color(v, "BgColor"))
            .transpose()?;
        self.font = self
            .font
            .as_deref()
            .map(|v| validate_font_id(v, "Font"))
            .transpose()?;
        self.english_font = self
            .english_font
            .as_deref()
            .map(|v| validate_font_id(v, "EnglishFont"))
            .transpose()?;
        Ok(self)
    }
}

pub async fn generate_and_apply_cover(
    state: &AppState,
    params: GenerateCoverParams,
) -> AppResult<GeneratedCoverOutcome> {
    let (kind, id) = parse_target_key_checked(&params.overrides.target_key)?;
    let canonical_key = format_cover_target_key(kind, id);
    let target_lock = target_cover_lock(&canonical_key);
    let _target_guard = target_lock.lock().await;

    let descriptor = resolve_target_descriptor(state, &canonical_key).await?;
    let cfg = load_config(state).await?;
    let overrides = params.overrides.validated()?;
    let rendered = render_for_descriptor(state, &descriptor, cfg, Some(&overrides)).await?;

    apply_rendered_cover(
        state,
        &descriptor,
        rendered,
        params.save_config.then_some(&overrides),
    )
    .await
}

pub(super) async fn apply_rendered_cover(
    state: &AppState,
    descriptor: &TargetDescriptor,
    rendered: RenderedCover,
    save_overrides: Option<&CoverOverrideParams>,
) -> AppResult<GeneratedCoverOutcome> {
    let owner_type = match descriptor.kind {
        CoverTargetKind::Library => "Library",
        CoverTargetKind::Collection => "Collection",
    };

    let image_tag = crate::image_store::save_imported_image_with_tag(
        state,
        owner_type,
        descriptor.target_id,
        "Primary",
        Some(0),
        &rendered.bytes,
        Some(rendered.content_type),
    )
    .await?;

    let generated_at = Utc::now().to_rfc3339();
    {
        let _guard = config_lock().lock().await;
        let mut latest_cfg = load_config(state).await?;
        let entry = latest_cfg
            .targets
            .entry(descriptor.target_key.clone())
            .or_default();
        if let Some(ov) = save_overrides {
            merge_override_params_into_target_config(entry, ov);
        }
        entry.last_generated_tag = Some(image_tag.clone());
        entry.last_generated_at = Some(generated_at);
        save_config(state, &latest_cfg).await?;
    }

    state.invalidate_media_read_cache().await;
    state.broadcast_image_change(descriptor.target_id);

    Ok(GeneratedCoverOutcome {
        target_key: descriptor.target_key.clone(),
        image_tag,
        width: rendered.width,
        height: rendered.height,
        palette_hex: rendered.palette_hex,
    })
}

fn merge_override_params_into_target_config(
    entry: &mut CoverTargetConfig,
    ov: &CoverOverrideParams,
) {
    entry.template = ov.template.or(entry.template);
    entry.aspect_ratio = ov.aspect_ratio.or(entry.aspect_ratio);
    entry.selection_mode = ov.selection_mode.or(entry.selection_mode);
    entry.color_mode = ov.color_mode.or(entry.color_mode);
    entry.font_scale = ov.font_scale.or(entry.font_scale);
    for (field, value) in [
        (&mut entry.bg_color, &ov.bg_color),
        (&mut entry.font, &ov.font),
        (&mut entry.english_font, &ov.english_font),
        (&mut entry.title, &ov.title),
        (&mut entry.subtitle, &ov.subtitle),
    ] {
        if let Some(value) = value {
            let trimmed = value.trim();
            *field = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
    }
    if let Some(ref pinned) = ov.pinned_item_ids {
        entry.pinned_item_ids = pinned.iter().copied().filter(|&id| id > 0).collect();
    }
    if let Some(ref excluded) = ov.excluded_item_ids {
        entry.excluded_item_ids = excluded.iter().copied().filter(|&id| id > 0).collect();
    }
}
