use super::*;

pub(super) fn canonical_external_media_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "series" | "show" | "tv" | "tvshow" | "tvshows" => "Series",
        _ => "Movie",
    }
}

fn collection_type_allows(collection_type: &str, item_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => item_type.eq_ignore_ascii_case("Movie"),
        "tvshows" => item_type.eq_ignore_ascii_case("Series"),
        _ => true,
    }
}

fn row_matches_tag_policy(row: &MediaItemRow, access: &UserAccessContext) -> bool {
    let Some(policy) = access.tag_visibility_policy.as_ref() else {
        return true;
    };
    let policy_tags: HashSet<String> = policy
        .tags
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    if policy_tags.is_empty() {
        return true;
    }
    let has_match = row.tags.as_array().is_some_and(|tags| {
        tags.iter().any(|entry| {
            let text = entry
                .as_str()
                .or_else(|| entry.get("Name").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            !text.is_empty() && policy_tags.contains(&text)
        })
    });
    if policy.inclusive {
        has_match
    } else {
        !has_match
    }
}

fn row_matches_user_visibility(
    row: &MediaItemRow,
    visible_physical: &HashSet<i64>,
    access: &UserAccessContext,
) -> bool {
    visible_physical.contains(&row.library_id)
        && emby_db::repo::items::matches_parental_rating_limit(
            row.official_rating.as_deref(),
            access.parental_rating_limit,
        )
        && row_matches_tag_policy(row, access)
}

async fn collect_pinned_entries(
    state: &ApiState,
    list: &ExternalListRow,
    visible_physical_ids: &[i64],
    visible_physical_set: &HashSet<i64>,
    access: &UserAccessContext,
    seen_local_ids: &mut HashSet<i64>,
    seen_entity_ids: &mut HashSet<i64>,
) -> AppResult<Vec<ChartEntry>> {
    if list.pinned_item_ids.is_empty() || visible_physical_ids.is_empty() {
        return Ok(Vec::new());
    }
    let pinned_rows = emby_db::repo::items::get_by_ids(&state.db, &list.pinned_item_ids).await?;
    let mut pinned_by_id: HashMap<i64, MediaItemRow> = pinned_rows
        .into_iter()
        .filter(|row| {
            row_matches_user_visibility(row, visible_physical_set, access)
                && collection_type_allows(&list.collection_type, &row.r#type)
        })
        .map(|row| (row.id, row))
        .collect();
    let mut out = Vec::new();
    for pinned_id in &list.pinned_item_ids {
        if let Some(row) = pinned_by_id.remove(pinned_id)
            && seen_entity_ids.insert(row.entity_id)
            && seen_local_ids.insert(row.id)
        {
            out.push(ChartEntry::Local(Box::new(row)));
        }
    }
    Ok(out)
}

pub(super) async fn assemble_chart_entries(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    visible_physical_ids: &[i64],
) -> AppResult<Vec<ChartEntry>> {
    let visible_physical_set: HashSet<i64> = visible_physical_ids.iter().copied().collect();

    let mut seen_local_ids = HashSet::new();
    let mut seen_entity_ids = HashSet::new();
    let mut entries = collect_pinned_entries(
        state,
        list,
        visible_physical_ids,
        &visible_physical_set,
        access,
        &mut seen_local_ids,
        &mut seen_entity_ids,
    )
    .await?;

    let items = emby_db::repo::external_lists::list_items(&state.db, list.id).await?;
    let matches = if visible_physical_ids.is_empty() || items.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::external_lists::match_items_to_local_versions(
            &state.db,
            &items,
            visible_physical_ids,
            access.visibility_policy(),
        )
        .await?
    };

    let mut matched_version_ids: Vec<i64> = matches.values().copied().collect();
    matched_version_ids.sort_unstable();
    matched_version_ids.dedup();
    let local_by_id: HashMap<i64, MediaItemRow> = if matched_version_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &matched_version_ids)
            .await?
            .into_iter()
            .filter(|row| row_matches_user_visibility(row, &visible_physical_set, access))
            .map(|row| (row.id, row))
            .collect()
    };

    for item in items {
        let item_type = canonical_external_media_type(&item.media_type);
        if !collection_type_allows(&list.collection_type, item_type) {
            continue;
        }
        if let Some(row) = matches
            .get(&item.id)
            .and_then(|version_id| local_by_id.get(version_id))
        {
            if seen_entity_ids.insert(row.entity_id) && seen_local_ids.insert(row.id) {
                entries.push(ChartEntry::Local(Box::new(row.clone())));
            }
            continue;
        }
        if list.show_missing_items {
            entries.push(ChartEntry::Virtual(Box::new(item)));
        }
    }

    if let Some(cap) = list.max_items.filter(|&n| n > 0) {
        entries.truncate(cap as usize);
    }
    Ok(entries)
}

pub(crate) async fn resolve_external_list_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
) -> AppResult<Option<ExternalListRow>> {
    if let Some(list_id) = external_list_id
        && let Some(row) = emby_db::repo::external_lists::get_by_id(&state.db, list_id).await?
    {
        return Ok(Some(row));
    }
    emby_db::repo::external_lists::get_by_target_library_id(&state.db, library_id).await
}

struct ExternalListVisibleSummary {
    visible_physical_ids: Vec<i64>,
    total_entries: i64,
    matched_local_targets: Vec<(i64, i64, &'static str)>,
}

/// Lightweight chart evaluation that computes visible count and matched local
/// `(entity_id, version_id, canonical_type)` targets WITHOUT hydrating full
/// `MediaItemRow` JSONB rows.
async fn summarize_external_list_visible_targets(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<ExternalListVisibleSummary> {
    if check_target_library_acl
        && let Some(target_lib_id) = list.target_library_id
        && !access.visible_library_ids.contains(&target_lib_id)
    {
        return Ok(ExternalListVisibleSummary {
            visible_physical_ids: Vec::new(),
            total_entries: 0,
            matched_local_targets: Vec::new(),
        });
    }

    let visible_physical_ids = emby_app::smart_collections::visible_physical_library_ids(
        state,
        &list.source_library_ids,
        access,
    )
    .await?;
    let policy = access.visibility_policy();

    let mut seen_local_ids = HashSet::new();
    let mut seen_entity_ids = HashSet::new();
    let mut matched_local_targets = Vec::new();
    let mut total_entries = 0usize;
    let cap = list.max_items.filter(|&n| n > 0).map(|n| n as usize);

    let pinned_targets = emby_db::repo::external_lists::filter_visible_pinned_targets(
        &state.db,
        &list.pinned_item_ids,
        &visible_physical_ids,
        &list.collection_type,
        policy,
    )
    .await?;
    for target in pinned_targets {
        if cap.is_some_and(|limit| total_entries >= limit) {
            break;
        }
        if seen_entity_ids.insert(target.entity_id) && seen_local_ids.insert(target.version_id) {
            let item_type = canonical_external_media_type(&target.media_type);
            matched_local_targets.push((target.entity_id, target.version_id, item_type));
            total_entries += 1;
        }
    }

    let stubs = emby_db::repo::external_lists::list_item_stubs(&state.db, list.id).await?;
    let matches = if visible_physical_ids.is_empty() || stubs.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::external_lists::match_items_to_local_targets(
            &state.db,
            &stubs,
            &visible_physical_ids,
            policy,
        )
        .await?
    };

    for stub in stubs {
        if cap.is_some_and(|limit| total_entries >= limit) {
            break;
        }
        let item_type = canonical_external_media_type(&stub.media_type);
        if !collection_type_allows(&list.collection_type, item_type) {
            continue;
        }
        if let Some(&target) = matches.get(&stub.id) {
            if seen_entity_ids.insert(target.entity_id) && seen_local_ids.insert(target.version_id)
            {
                matched_local_targets.push((target.entity_id, target.version_id, item_type));
                total_entries += 1;
            }
            continue;
        }
        if list.show_missing_items {
            total_entries += 1;
        }
    }

    Ok(ExternalListVisibleSummary {
        visible_physical_ids,
        total_entries: total_entries as i64,
        matched_local_targets,
    })
}

pub(crate) async fn external_list_visible_count(
    state: &ApiState,
    list: &ExternalListRow,
    access: &UserAccessContext,
    check_target_library_acl: bool,
) -> AppResult<i64> {
    let summary =
        summarize_external_list_visible_targets(state, list, access, check_target_library_acl)
            .await?;
    Ok(summary.total_entries)
}

pub(crate) async fn external_list_visible_count_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
) -> AppResult<i64> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok(0);
    };
    external_list_visible_count(state, &list, access, true).await
}

/// Returns `(effective_physical_library_ids, matched_local_targets)` where each
/// target is `(entity_id, primary_version_id)`, optionally filtered to
/// `allowed_lowercase_types`. Used by `/Years`, `/Tags`, `/Genres`, `/Studios`,
/// `/Items/Prefixes`, and `/Shows/NextUp` without hydrating full `MediaItemRow`s.
pub(crate) async fn matched_local_targets_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    allowed_lowercase_types: Option<&[String]>,
) -> AppResult<(Vec<i64>, Vec<(i64, i64)>)> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let summary = summarize_external_list_visible_targets(state, &list, access, true).await?;
    let filtered = summary
        .matched_local_targets
        .into_iter()
        .filter(|&(_, _, item_type)| {
            allowed_lowercase_types.is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(item_type))
            })
        })
        .map(|(entity_id, version_id, _)| (entity_id, version_id))
        .collect();
    Ok((summary.visible_physical_ids, filtered))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_external_list_for_library(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    user_id: Uuid,
    filters: &ExternalListEvalFilters<'_>,
    options: ItemListOptions<'_>,
) -> AppResult<(Vec<Value>, i32)> {
    let Some(list) = resolve_external_list_for_library(state, library_id, external_list_id).await?
    else {
        return Ok((Vec::new(), 0));
    };
    if list
        .target_library_id
        .is_some_and(|id| !access.visible_library_ids.contains(&id))
    {
        return Ok((Vec::new(), 0));
    }
    let visible = emby_app::smart_collections::visible_physical_library_ids(
        state,
        &list.source_library_ids,
        access,
    )
    .await?;
    evaluate_external_list_page(state, &list, access, user_id, filters, options, &visible).await
}
