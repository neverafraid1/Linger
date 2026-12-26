use super::*;

pub async fn list_targets(
    state: &AppState,
    cfg: &CoverGeneratorConfig,
) -> AppResult<Vec<CoverTargetSummary>> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let collections = emby_db::repo::collections::get_all(&state.db).await?;

    let library_ids: Vec<i64> = libraries.iter().map(|lib| lib.id).collect();
    let collection_ids: Vec<i64> = collections.iter().map(|col| col.id).collect();

    let library_tags: HashMap<i64, String> =
        emby_db::repo::images::list_owner_primary_tags(&state.db, "Library", &library_ids, false)
            .await?
            .into_iter()
            .collect();
    let collection_tags: HashMap<i64, String> = emby_db::repo::images::list_owner_primary_tags(
        &state.db,
        "Collection",
        &collection_ids,
        false,
    )
    .await?
    .into_iter()
    .collect();

    let mut summaries = Vec::with_capacity(libraries.len() + collections.len());
    for lib in libraries {
        let current_tag = library_tags.get(&lib.id).cloned();
        let is_virtual = lib.is_virtual();
        summaries.push(build_target_summary(
            cfg,
            CoverTargetKind::Library,
            lib.id,
            lib.name,
            Some(lib.r#type),
            is_virtual,
            current_tag,
        ));
    }
    for col in collections {
        let current_tag = collection_tags.get(&col.id).cloned();
        summaries.push(build_target_summary(
            cfg,
            CoverTargetKind::Collection,
            col.id,
            col.name,
            None,
            false,
            current_tag,
        ));
    }
    Ok(summaries)
}

pub(super) fn build_target_summary(
    cfg: &CoverGeneratorConfig,
    kind: CoverTargetKind,
    id: i64,
    name: String,
    collection_type: Option<String>,
    is_virtual: bool,
    current_image_tag: Option<String>,
) -> CoverTargetSummary {
    let target_key = format_cover_target_key(kind, id);
    let mut target_cfg = cfg.targets.get(&target_key).cloned().unwrap_or_default();
    if cfg
        .excluded_target_keys
        .iter()
        .any(|key| key == &target_key)
    {
        target_cfg.excluded = true;
    }

    let has_primary_image = current_image_tag.is_some();
    let is_generated_cover = current_image_tag.is_some()
        && current_image_tag.as_deref() == target_cfg.last_generated_tag.as_deref();
    let has_manual_cover = has_primary_image && !is_generated_cover;
    let default_subtitle = default_english_subtitle_for_kind(&name, kind);

    CoverTargetSummary {
        target_key,
        kind,
        id,
        name,
        collection_type,
        is_virtual,
        default_aspect_ratio: kind.default_aspect_ratio(),
        default_subtitle,
        has_primary_image,
        is_generated_cover,
        has_manual_cover,
        current_image_tag,
        config: target_cfg,
    }
}

pub async fn resolve_target_descriptor(
    state: &AppState,
    raw_target_key: &str,
) -> AppResult<TargetDescriptor> {
    let (kind, id) = parse_target_key_checked(raw_target_key)?;
    let target_key = format_cover_target_key(kind, id);
    match kind {
        CoverTargetKind::Library => {
            let library = emby_db::repo::libraries::get_by_id(&state.db, id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Library target '{target_key}' not found"))
                })?;
            let name = library.name.clone();
            let collection_type = Some(library.r#type.clone());
            let (is_virtual, source) = match library.virtual_library_config() {
                Some(config) => (
                    true,
                    TargetSource::VirtualLibrary {
                        library,
                        config: Box::new(config),
                    },
                ),
                None => (false, TargetSource::PhysicalLibrary(library)),
            };
            Ok(TargetDescriptor {
                target_key,
                kind,
                target_id: id,
                name,
                collection_type,
                is_virtual,
                source,
            })
        }
        CoverTargetKind::Collection => {
            let collection = emby_db::repo::collections::get_by_id(&state.db, id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Collection target '{target_key}' not found"))
                })?;
            let name = collection.name.clone();
            Ok(TargetDescriptor {
                target_key,
                kind,
                target_id: id,
                name,
                collection_type: None,
                is_virtual: false,
                source: TargetSource::Collection(collection),
            })
        }
    }
}
