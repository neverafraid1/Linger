use super::*;

pub async fn generate_batch_covers(
    state: &AppState,
    target_keys: Option<Vec<String>>,
    force: bool,
    cancel_rx: Option<watch::Receiver<bool>>,
    task_key: Option<&str>,
) -> AppResult<BatchGenerateOutcome> {
    let _batch_guard = batch_lock().lock().await;
    let initial_cfg = load_config(state).await?;
    let all_targets = list_targets(state, &initial_cfg).await?;
    let mut outcome = BatchGenerateOutcome::default();

    let selected_targets = select_batch_targets(all_targets, target_keys, &mut outcome)?;
    let total = selected_targets.len();
    for (idx, target) in selected_targets.into_iter().enumerate() {
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
            break;
        }
        process_single_batch_target(state, target, force, cancel_rx.as_ref(), &mut outcome).await;
        if let Some(key) = task_key
            && total > 0
        {
            let pct = ((idx + 1) as f32 / total as f32) * 100.0;
            let _ = emby_db::repo::tasks::set_progress_by_key(&state.db, key, pct).await;
        }
    }

    if let Some(key) = task_key
        && !cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
    {
        let _ = emby_db::repo::tasks::set_progress_by_key(&state.db, key, 100.0).await;
    }

    Ok(outcome)
}

fn select_batch_targets(
    all_targets: Vec<CoverTargetSummary>,
    requested_keys: Option<Vec<String>>,
    outcome: &mut BatchGenerateOutcome,
) -> AppResult<Vec<CoverTargetSummary>> {
    let Some(raw_keys) = requested_keys else {
        return Ok(all_targets);
    };
    let canonical_keys = parse_and_dedupe_target_keys(&raw_keys)?;
    let mut by_key: HashMap<String, CoverTargetSummary> = all_targets
        .into_iter()
        .map(|summary| (summary.target_key.clone(), summary))
        .collect();
    let mut selected = Vec::with_capacity(canonical_keys.len());
    for key in canonical_keys {
        if let Some(summary) = by_key.remove(&key) {
            selected.push(summary);
        } else {
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: key.clone(),
                name: key,
                status: BatchItemStatus::Failed,
                image_tag: None,
                error: Some("Target not found".to_string()),
            });
        }
    }
    Ok(selected)
}

async fn process_single_batch_target(
    state: &AppState,
    target: CoverTargetSummary,
    force: bool,
    cancel_rx: Option<&watch::Receiver<bool>>,
    outcome: &mut BatchGenerateOutcome,
) {
    // Hold the per-target lock across live-state check, render, and atomic
    // Primary image + `last_generated_tag` persistence so concurrent single-target
    // generations cannot tear `(Primary tag, last_generated_tag)` or clobber manual covers.
    let target_lock = target_cover_lock(&target.target_key);
    let _target_guard = target_lock.lock().await;

    // Re-read fresh config and current Primary image tag right before rendering
    // so concurrent exclusions or manual cover uploads are never clobbered.
    let live_check = inspect_live_batch_guard(state, &target).await;
    let (fresh_cfg, is_excluded, live_tag, is_manual) = match live_check {
        Ok(tuple) => tuple,
        Err(error) => {
            warn!(
                target_key = %target.target_key,
                %error,
                "Failed to refresh live cover state before batch render"
            );
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Failed,
                image_tag: target.current_image_tag,
                error: Some(error.to_string()),
            });
            return;
        }
    };

    if is_excluded {
        outcome.skipped_excluded += 1;
        outcome.results.push(BatchItemOutcome {
            target_key: target.target_key,
            name: target.name,
            status: BatchItemStatus::SkippedExcluded,
            image_tag: live_tag,
            error: None,
        });
        return;
    }

    if !force && fresh_cfg.respect_manual_covers && is_manual {
        outcome.skipped_manual += 1;
        outcome.results.push(BatchItemOutcome {
            target_key: target.target_key,
            name: target.name,
            status: BatchItemStatus::SkippedManual,
            image_tag: live_tag,
            error: None,
        });
        return;
    }

    let result: AppResult<_> = async {
        let descriptor = resolve_target_descriptor(state, &target.target_key).await?;
        let rendered = render_for_descriptor(state, &descriptor, fresh_cfg, None).await?;
        if cancel_rx.is_some_and(|rx| *rx.borrow()) {
            return Ok(None);
        }
        // Final TOCTOU check before persisting in case a manual cover landed during render.
        let (post_cfg, post_excluded, post_tag, post_manual) =
            inspect_live_batch_guard(state, &target).await?;
        if post_excluded {
            return Ok(Some(Err((BatchItemStatus::SkippedExcluded, post_tag))));
        }
        if !force && post_cfg.respect_manual_covers && post_manual {
            return Ok(Some(Err((BatchItemStatus::SkippedManual, post_tag))));
        }
        let generated = apply_rendered_cover(state, &descriptor, rendered, None).await?;
        Ok(Some(Ok(generated)))
    }
    .await;

    match result {
        Ok(None) => {}
        Ok(Some(Ok(generated))) => {
            outcome.generated += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Generated,
                image_tag: Some(generated.image_tag),
                error: None,
            });
        }
        Ok(Some(Err((status, tag)))) => {
            match status {
                BatchItemStatus::SkippedExcluded => outcome.skipped_excluded += 1,
                BatchItemStatus::SkippedManual => outcome.skipped_manual += 1,
                _ => {}
            }
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status,
                image_tag: tag,
                error: None,
            });
        }
        Err(error) => {
            warn!(
                target_key = %target.target_key,
                %error,
                "Failed to generate cover in batch run"
            );
            outcome.failed += 1;
            outcome.results.push(BatchItemOutcome {
                target_key: target.target_key,
                name: target.name,
                status: BatchItemStatus::Failed,
                image_tag: live_tag,
                error: Some(error.to_string()),
            });
        }
    }
}

async fn inspect_live_batch_guard(
    state: &AppState,
    target: &CoverTargetSummary,
) -> AppResult<(CoverGeneratorConfig, bool, Option<String>, bool)> {
    let cfg = load_config(state).await?;
    let target_cfg = cfg.targets.get(&target.target_key);
    let is_excluded = target_cfg.is_some_and(|t| t.excluded)
        || cfg
            .excluded_target_keys
            .iter()
            .any(|k| k == &target.target_key);
    let owner_type = match target.kind {
        CoverTargetKind::Library => "Library",
        CoverTargetKind::Collection => "Collection",
    };
    let live_tag = emby_db::repo::images::get_owner_image_path_and_tag(
        &state.db, owner_type, target.id, "Primary", 0,
    )
    .await?
    .map(|(_, tag)| tag);
    let last_generated_tag = target_cfg.and_then(|t| t.last_generated_tag.as_deref());
    let has_manual_cover = match live_tag.as_deref() {
        Some(tag) if !tag.is_empty() => last_generated_tag != Some(tag),
        _ => false,
    };
    Ok((cfg, is_excluded, live_tag, has_manual_cover))
}
