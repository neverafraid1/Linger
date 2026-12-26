use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UniversalBoxsetScope {
    pub(super) allowed_library_ids: Vec<i64>,
    pub(super) max_parental_rating: Option<i32>,
    pub(super) exclude_unrated: bool,
    pub(super) blocked_tags: Vec<String>,
    pub(super) inclusive_tag_allowlists: Vec<Vec<String>>,
}

fn parse_policy_enabled_folder_ids(policy: &serde_json::Value) -> HashSet<i64> {
    policy
        .get("EnabledFolders")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| match value {
            serde_json::Value::String(s) => crate::resource_ids::parse_media_id(s),
            serde_json::Value::Number(n) => n.as_i64().filter(|id| *id > 3),
            _ => None,
        })
        .collect()
}

fn policy_blocks_unrated_items(policy: &serde_json::Value) -> bool {
    match policy.get("BlockUnratedItems") {
        Some(serde_json::Value::Bool(flag)) => *flag,
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .any(|entry| !entry.trim().is_empty()),
        _ => false,
    }
}

/// Computes the universally safe visibility intersection across all active
/// non-admin users for the single shared system `boxsets` library cover.
/// Returns `None` if no libraries or ratings remain universally accessible.
pub(super) fn compute_universal_boxset_scope(
    all_content_library_ids: &[i64],
    users: &[emby_db::models::UserRow],
) -> Option<UniversalBoxsetScope> {
    let mut allowed: Vec<i64> = all_content_library_ids.to_vec();
    allowed.sort_unstable();
    allowed.dedup();
    if allowed.is_empty() {
        return None;
    }

    let mut max_parental_rating: Option<i32> = None;
    let mut exclude_unrated = false;
    let mut blocked_tags_set: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut inclusive_tag_allowlists: Vec<Vec<String>> = Vec::new();

    for user in users {
        let policy = &user.policy;
        let policy_disabled = policy
            .get("IsDisabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if user.is_disabled || policy_disabled {
            continue;
        }
        let is_admin = policy
            .get("IsAdministrator")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if is_admin {
            continue;
        }

        let enable_all = policy
            .get("EnableAllFolders")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if !enable_all {
            let enabled = parse_policy_enabled_folder_ids(policy);
            allowed.retain(|id| enabled.contains(id));
            if allowed.is_empty() {
                return None;
            }
        }

        if let Some(rating) = policy
            .get("MaxParentalRating")
            .and_then(serde_json::Value::as_i64)
            .and_then(|value| i32::try_from(value).ok())
        {
            if rating < 0 {
                return None;
            }
            max_parental_rating = Some(match max_parental_rating {
                Some(existing) => existing.min(rating),
                None => rating,
            });
        }

        if policy_blocks_unrated_items(policy) {
            exclude_unrated = true;
        }

        let tags: Vec<String> = policy
            .get("BlockedTags")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_lowercase)
            .collect();
        if !tags.is_empty() {
            let inclusive = policy
                .get("IsTagBlockingModeInclusive")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if inclusive {
                let mut deduped = tags;
                deduped.sort();
                deduped.dedup();
                inclusive_tag_allowlists.push(deduped);
            } else {
                blocked_tags_set.extend(tags);
            }
        }
    }

    Some(UniversalBoxsetScope {
        allowed_library_ids: allowed,
        max_parental_rating,
        exclude_unrated,
        blocked_tags: blocked_tags_set.into_iter().collect(),
        inclusive_tag_allowlists,
    })
}

pub(super) async fn collect_boxsets_library_candidates(
    state: &AppState,
    library: &LibraryRow,
    mode: CoverSelectionMode,
    excluded_set: &HashSet<i64>,
    candidate_limit: usize,
) -> AppResult<Vec<i64>> {
    let grouped = if emby_db::repo::libraries::is_system_boxsets_library(library) {
        let content_library_ids: Vec<i64> = emby_db::repo::libraries::list_ids_and_types(&state.db)
            .await?
            .into_iter()
            .filter_map(|(id, is_system_boxsets)| (!is_system_boxsets).then_some(id))
            .collect();
        let users = emby_db::repo::users::get_all(&state.db).await?;
        let Some(universal) = compute_universal_boxset_scope(&content_library_ids, &users) else {
            return Ok(Vec::new());
        };
        let db_scope = emby_db::repo::collections::PublicCollectionSampleScope {
            allowed_library_ids: Some(&universal.allowed_library_ids),
            max_parental_rating: universal.max_parental_rating,
            exclude_unrated: universal.exclude_unrated,
            blocked_tags: &universal.blocked_tags,
            inclusive_tag_allowlists: &universal.inclusive_tag_allowlists,
        };
        emby_db::repo::collections::list_non_empty_public_collection_item_ids(
            &state.db,
            &db_scope,
            MAX_BOXSET_SAMPLE_COLLECTIONS,
        )
        .await?
    } else {
        emby_db::repo::collections::list_non_empty_public_collection_item_ids(
            &state.db,
            &emby_db::repo::collections::PublicCollectionSampleScope::default(),
            MAX_BOXSET_SAMPLE_COLLECTIONS,
        )
        .await?
    };

    if grouped.is_empty() {
        return Ok(Vec::new());
    }
    let per_collection_items: Vec<Vec<i64>> = grouped.into_iter().map(|(_, ids)| ids).collect();
    let pool_limit = candidate_limit.saturating_mul(3).max(MIN_CANDIDATE_POOL);
    let sample_ids = sample_boxset_item_ids(&per_collection_items, excluded_set, pool_limit);
    let mut ordered = order_hydrated_versions(state, &sample_ids, mode).await?;
    ordered.truncate(candidate_limit);
    Ok(ordered)
}

pub(super) fn sample_boxset_item_ids(
    per_collection_items: &[Vec<i64>],
    excluded_set: &HashSet<i64>,
    sample_limit: usize,
) -> Vec<i64> {
    if per_collection_items.is_empty() || sample_limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut sample_ids = Vec::with_capacity(sample_limit);
    let mut depth = 0usize;
    loop {
        let mut any_remaining = false;
        for items in per_collection_items {
            let Some(&item_id) = items.get(depth) else {
                continue;
            };
            any_remaining = true;
            if !excluded_set.contains(&item_id) && seen.insert(item_id) {
                sample_ids.push(item_id);
                if sample_ids.len() >= sample_limit {
                    return sample_ids;
                }
            }
        }
        if !any_remaining {
            break;
        }
        depth += 1;
    }
    sample_ids
}
