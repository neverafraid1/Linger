use super::*;

#[allow(clippy::too_many_arguments)]
pub async fn collect_target_posters(
    state: &AppState,
    target: &TargetDescriptor,
    mode: CoverSelectionMode,
    pinned: &[i64],
    excluded: &[i64],
    prefer_backdrop: bool,
    seed: u64,
    limit: usize,
) -> AppResult<Vec<CoverPosterInput>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let candidate_limit = (limit.saturating_mul(5)).clamp(MIN_CANDIDATE_POOL, MAX_CANDIDATE_POOL);
    let pinned_entities = resolve_pinned_entities(state, pinned).await?;
    let excluded_set: HashSet<i64> = excluded.iter().copied().filter(|&id| id > 0).collect();

    let mut source_candidates = match &target.source {
        TargetSource::PhysicalLibrary(library) => {
            collect_physical_library_candidates(
                state,
                library,
                mode,
                &excluded_set,
                candidate_limit,
            )
            .await?
        }
        TargetSource::VirtualLibrary { library, config } => {
            collect_virtual_library_candidates(
                state,
                library,
                config,
                mode,
                &excluded_set,
                candidate_limit,
            )
            .await?
        }
        TargetSource::Collection(collection) => {
            collect_collection_candidates(state, collection, mode, &excluded_set).await?
        }
    };

    if mode == CoverSelectionMode::Random && source_candidates.len() > 1 {
        let mix_seed = seed ^ (target.target_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        deterministic_shuffle(&mut source_candidates, mix_seed);
    }

    let mut ordered_entity_ids =
        Vec::with_capacity(pinned_entities.len() + source_candidates.len());
    let mut seen_entities = HashSet::new();
    for entity_id in pinned_entities {
        if seen_entities.insert(entity_id) {
            ordered_entity_ids.push(entity_id);
        }
    }
    for entity_id in source_candidates {
        if seen_entities.insert(entity_id) {
            ordered_entity_ids.push(entity_id);
        }
    }

    read_local_entity_posters(state, &ordered_entity_ids, prefer_backdrop, limit).await
}

async fn resolve_pinned_entities(state: &AppState, pinned: &[i64]) -> AppResult<Vec<i64>> {
    let clean_ids: Vec<i64> = pinned.iter().copied().filter(|&id| id > 0).collect();
    if clean_ids.is_empty() {
        return Ok(Vec::new());
    }
    let by_version = emby_db::repo::items::entity_ids_for_versions(&state.db, &clean_ids).await?;
    let mut entities = Vec::with_capacity(clean_ids.len());
    for version_id in clean_ids {
        if let Some(&entity_id) = by_version.get(&version_id) {
            entities.push(entity_id);
        }
    }
    Ok(entities)
}

async fn collect_physical_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    if library.r#type.eq_ignore_ascii_case("boxsets") {
        return collect_boxsets_library_candidates(
            state,
            library,
            mode,
            excluded_set,
            candidate_limit,
        )
        .await;
    }

    let (sort_by, sort_order) = sql_sort_for_selection_mode(mode);
    let excluded_vec: Vec<i64> = excluded_set.iter().copied().collect();
    let base_query = ItemQuery {
        library_id: Some(library.id),
        item_types: Some(vec!["Movie".into(), "Series".into()]),
        exclude_ids: (!excluded_vec.is_empty()).then(|| excluded_vec.clone()),
        collapse_media_versions: true,
        sort_by: Some(sort_by.to_string()),
        sort_order: Some(sort_order.to_string()),
        start_index: 0,
        limit: Some(candidate_limit as i64),
        skip_total_count: true,
        ..ItemQuery::default()
    };

    let primary_rows = emby_db::repo::items::query_items(&state.db, &base_query)
        .await?
        .items;
    if !primary_rows.is_empty() {
        return Ok(prioritize_artwork_entity_ids(primary_rows));
    }

    // Fallback for non-Movie/Series physical libraries (e.g. home videos / music videos).
    let fallback_query = ItemQuery {
        item_types: Some(vec!["Video".into(), "MusicVideo".into()]),
        ..base_query
    };
    let fallback_rows = emby_db::repo::items::query_items(&state.db, &fallback_query)
        .await?
        .items;
    Ok(prioritize_artwork_entity_ids(fallback_rows))
}

async fn collect_virtual_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    config: &VirtualLibraryConfig,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    if config.mode == VirtualLibraryMode::ExternalList {
        return collect_external_list_library_candidates(
            state,
            library,
            config,
            mode,
            excluded_set,
            candidate_limit,
        )
        .await;
    }

    let source_ids = physical_library_ids(state, &config.source_library_ids, None, None).await?;
    if source_ids.is_empty() {
        return Ok(Vec::new());
    }

    let (sort_by, sort_order) = sql_sort_for_selection_mode(mode);
    let excluded_vec: Vec<i64> = excluded_set.iter().copied().collect();
    let allowed_types = virtual_library_allowed_types(&library.r#type);
    let (item_type, item_types) = if allowed_types.len() == 1 {
        (allowed_types.into_iter().next(), None)
    } else {
        (None, Some(allowed_types))
    };

    let virtual_rule = crate::smart_collections::build_virtual_library_rules(config, Utc::now());
    let query = ItemQuery {
        library_ids: Some(source_ids),
        item_type,
        item_types,
        exclude_ids: (!excluded_vec.is_empty()).then_some(excluded_vec),
        collapse_media_versions: true,
        sort_by: Some(sort_by.to_string()),
        sort_order: Some(sort_order.to_string()),
        start_index: 0,
        limit: Some(candidate_limit as i64),
        skip_total_count: true,
        virtual_rule: Some(virtual_rule),
        ..ItemQuery::default()
    };

    let rows = emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items;
    Ok(prioritize_artwork_entity_ids(rows))
}

async fn collect_external_list_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    config: &VirtualLibraryConfig,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    let list = match config.external_list_id {
        Some(list_id) => emby_db::repo::external_lists::get_by_id(&state.db, list_id).await?,
        None => {
            emby_db::repo::external_lists::get_by_target_library_id(&state.db, library.id).await?
        }
    };
    let Some(list) = list else {
        return Ok(Vec::new());
    };

    let source_ids = physical_library_ids(state, &list.source_library_ids, None, None).await?;
    if source_ids.is_empty() {
        return Ok(Vec::new());
    }

    let policy = VisibilityPolicy::default();
    let pinned_targets = emby_db::repo::external_lists::filter_visible_pinned_targets(
        &state.db,
        &list.pinned_item_ids,
        &source_ids,
        &list.collection_type,
        policy,
    )
    .await?;
    let max_items = list.max_items.filter(|&m| m > 0).map(|m| m as usize);
    let effective_limit = max_items.map_or(candidate_limit, |cap| cap.min(candidate_limit));
    let mut ordered_versions = Vec::new();
    let mut seen_versions = HashSet::new();
    for target in pinned_targets {
        if !excluded_set.contains(&target.version_id) && seen_versions.insert(target.version_id) {
            ordered_versions.push(target.version_id);
            if ordered_versions.len() >= effective_limit {
                break;
            }
        }
    }
    if ordered_versions.len() < effective_limit {
        let stubs = emby_db::repo::external_lists::list_item_stubs(&state.db, list.id).await?;
        let matched_map = emby_db::repo::external_lists::match_items_to_local_targets(
            &state.db,
            &stubs,
            &source_ids,
            policy,
        )
        .await?;

        for stub in stubs {
            if !external_list_collection_type_allows(&list.collection_type, &stub.media_type) {
                continue;
            }
            if let Some(local) = matched_map.get(&stub.id)
                && !excluded_set.contains(&local.version_id)
                && seen_versions.insert(local.version_id)
            {
                ordered_versions.push(local.version_id);
                if ordered_versions.len() >= effective_limit {
                    break;
                }
            }
        }
    }

    order_hydrated_versions(state, &ordered_versions, mode).await
}

fn external_list_collection_type_allows(collection_type: &str, media_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => media_type.eq_ignore_ascii_case("movie"),
        "tvshows" => {
            media_type.eq_ignore_ascii_case("tv") || media_type.eq_ignore_ascii_case("series")
        }
        _ => true,
    }
}

async fn collect_collection_candidates(
    state: &AppState,
    collection: &CollectionRow,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
) -> AppResult<Vec<i64>> {
    let member_ids: Vec<i64> = emby_db::repo::collections::get_item_ids(&state.db, collection.id)
        .await?
        .into_iter()
        .filter(|id| !excluded_set.contains(id))
        .collect();
    order_hydrated_versions(state, &member_ids, mode).await
}

pub(super) async fn order_hydrated_versions(
    state: &AppState,
    ordered_version_ids: &[i64],
    mode: CoverSelectionMode,
) -> AppResult<Vec<i64>> {
    if ordered_version_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = emby_db::repo::items::cover_candidates(&state.db, ordered_version_ids).await?;
    let mut by_id: HashMap<i64, CoverCandidate> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    let mut ranked: Vec<(usize, CoverCandidate)> = ordered_version_ids
        .iter()
        .enumerate()
        .filter_map(|(pos, id)| by_id.remove(id).map(|row| (pos, row)))
        .collect();

    match mode {
        CoverSelectionMode::TopRated => {
            ranked.sort_by(|(pos_a, a), (pos_b, b)| {
                let rating_a = a.community_rating.unwrap_or(-1.0);
                let rating_b = b.community_rating.unwrap_or(-1.0);
                rating_b.total_cmp(&rating_a).then_with(|| pos_a.cmp(pos_b))
            });
        }
        CoverSelectionMode::RecentlyAdded => {
            ranked.sort_by(|(pos_a, a), (pos_b, b)| {
                b.date_created
                    .cmp(&a.date_created)
                    .then_with(|| pos_a.cmp(pos_b))
            });
        }
        CoverSelectionMode::Random => {}
    }

    let ordered_rows = ranked
        .into_iter()
        .map(|(_, row)| (row.entity_id, row.image_tags, row.backdrop_image_tags));
    Ok(prioritize_artwork(ordered_rows))
}

fn prioritize_artwork_entity_ids(rows: Vec<MediaItemRow>) -> Vec<i64> {
    prioritize_artwork(
        rows.into_iter()
            .map(|row| (row.entity_id, row.image_tags, row.backdrop_image_tags)),
    )
}

fn prioritize_artwork(
    rows: impl Iterator<Item = (i64, serde_json::Value, serde_json::Value)>,
) -> Vec<i64> {
    let mut with_art = Vec::new();
    let mut without_art = Vec::new();
    for (id, tags, backdrops) in rows {
        if tags
            .get("Primary")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|tag| !tag.is_empty())
            || backdrops.as_array().is_some_and(|tags| !tags.is_empty())
        {
            with_art.push(id);
        } else {
            without_art.push(id);
        }
    }
    with_art.extend(without_art);
    with_art
}

fn sql_sort_for_selection_mode(mode: CoverSelectionMode) -> (&'static str, &'static str) {
    match mode {
        CoverSelectionMode::TopRated => ("CommunityRating,DateCreated", "Descending,Descending"),
        CoverSelectionMode::RecentlyAdded => ("DateCreated", "Descending"),
        CoverSelectionMode::Random => ("CommunityRating,DateCreated", "Descending,Descending"),
    }
}
