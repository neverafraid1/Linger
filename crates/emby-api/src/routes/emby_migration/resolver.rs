//! Unified source-to-local media identity resolver for Emby migration.
//!
//! Used consistently across collections, user watch/favorite state, and user
//! playlists. Returns [`ResolvedMediaRef`] so database transactions always
//! resolve live `user_data_key` values under Linlang's strict lock hierarchy
//! (Tier 1d advisory -> Tier 2a versions -> Tier 2c entities -> Tier 3 state).

use std::collections::{HashMap, HashSet};

use emby_core::error::AppResult;
use emby_db::repo::{
    items::{self, MigrationMediaCandidate, TvChildMigrationCandidate},
    user_data_key::{
        CandidateSelection, ResolvedMediaRef, derive_entity_user_data_keys,
        has_trusted_provider_conflict, is_entity_fallback_key, select_unambiguous_candidate,
        trusted_provider_pairs_from_json,
    },
};
use serde_json::Value;
use uuid::Uuid;

use super::*;

#[derive(Debug, Clone)]
pub(super) struct SourceMediaDescriptor {
    pub(super) source_item_id: String,
    pub(super) item_type: String,
    pub(super) path: Option<String>,
    pub(super) provider_ids: Value,
    pub(super) series_id: Option<String>,
    pub(super) parent_index_number: Option<i32>,
    pub(super) index_number: Option<i32>,
}

impl SourceMediaDescriptor {
    pub(super) fn from_value(item: &Value) -> Option<Self> {
        Some(Self {
            source_item_id: string_field(item, "Id")?,
            item_type: string_field(item, "Type").unwrap_or_else(|| "Video".into()),
            path: string_field(item, "Path"),
            provider_ids: item
                .get("ProviderIds")
                .cloned()
                .unwrap_or_else(|| json!({})),
            series_id: string_field(item, "SeriesId"),
            parent_index_number: i32_field(item, "ParentIndexNumber"),
            index_number: i32_field(item, "IndexNumber"),
        })
    }

    pub(super) fn from_user_state(s: &SourceUserItemState) -> Self {
        Self {
            source_item_id: s.source_item_id.clone(),
            item_type: s.item_type.clone(),
            path: s.path.clone(),
            provider_ids: s.provider_ids.clone(),
            series_id: s.series_id.clone(),
            parent_index_number: s.parent_index_number,
            index_number: s.index_number,
        }
    }

    pub(super) fn from_playlist_member(m: &SourcePlaylistMember) -> Self {
        Self {
            source_item_id: m.source_item_id.clone(),
            item_type: m.item_type.clone(),
            path: m.path.clone(),
            provider_ids: m.provider_ids.clone(),
            series_id: m.series_id.clone(),
            parent_index_number: m.parent_index_number,
            index_number: m.index_number,
        }
    }
}

/// Batch-populates parent Series `ProviderIds` for any Season/Episode
/// descriptors whose `series_id` is not yet cached.
pub(super) async fn ensure_series_providers(
    source: &SourceEmby,
    descriptors: &[SourceMediaDescriptor],
    cache: &mut HashMap<String, Value>,
) -> AppResult<()> {
    let mut missing: Vec<String> = descriptors
        .iter()
        .filter(|d| matches!(d.item_type.as_str(), "Season" | "Episode"))
        .filter_map(|d| d.series_id.as_ref())
        .filter(|sid| !cache.contains_key(*sid))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        return Ok(());
    }
    let fetched = source.items_provider_ids_by_ids(&missing).await?;
    for id in missing {
        let providers = fetched.get(&id).cloned().unwrap_or_else(|| json!({}));
        cache.insert(id, providers);
    }
    Ok(())
}

/// Selects a single unambiguous local version UUID from candidate matches
/// using the shared [`select_unambiguous_candidate`] rule.
fn pick_unambiguous_candidate(
    candidates: &[MigrationMediaCandidate],
    expected_type: &str,
    source_providers: &Value,
    preferred_libraries: &HashSet<Uuid>,
) -> Option<Uuid> {
    let expected_pairs = trusted_provider_pairs_from_json(source_providers);
    let filtered = candidates
        .iter()
        .filter(|c| {
            c.media_type.eq_ignore_ascii_case(expected_type)
                && !has_trusted_provider_conflict(&expected_pairs, &c.provider_ids)
        })
        .map(|c| (c.version_id, Some(c.library_id), c.user_data_key.as_str()));
    match select_unambiguous_candidate(filtered, Some(preferred_libraries)) {
        CandidateSelection::Unique(ver_id) => Some(ver_id),
        CandidateSelection::Empty | CandidateSelection::Ambiguous => None,
    }
}

fn pick_unambiguous_tv_child(
    candidates: &[&TvChildMigrationCandidate],
    source_series_pairs: &[(String, String)],
    source_child_providers: &Value,
    preferred_libraries: &HashSet<Uuid>,
) -> Option<Uuid> {
    let child_pairs = trusted_provider_pairs_from_json(source_child_providers);
    let filtered = candidates
        .iter()
        .copied()
        .filter(|c| {
            !has_trusted_provider_conflict(source_series_pairs, &c.series_provider_ids)
                && !has_trusted_provider_conflict(&child_pairs, &c.provider_ids)
        })
        .map(|c| (c.version_id, Some(c.library_id), c.user_data_key.as_str()));
    match select_unambiguous_candidate(filtered, Some(preferred_libraries)) {
        CandidateSelection::Unique(ver_id) => Some(ver_id),
        CandidateSelection::Empty | CandidateSelection::Ambiguous => None,
    }
}

/// Resolves parent Series trusted provider pairs for a Season/Episode,
/// preferring the parent Series object in `series_provider_cache` and falling
/// back to the child's own `TmdbSeries` tag (matching `derive_entity_user_data_keys`).
fn effective_series_provider_pairs(
    d: &SourceMediaDescriptor,
    series_provider_cache: &HashMap<String, Value>,
) -> Vec<(String, String)> {
    if let Some(sid) = &d.series_id
        && let Some(series_pids) = series_provider_cache.get(sid)
    {
        let pairs = trusted_provider_pairs_from_json(series_pids);
        if !pairs.is_empty() {
            return pairs;
        }
    }
    if let Some(tmdb_series) = provider_id(&d.provider_ids, "TmdbSeries") {
        return vec![("tmdb".to_owned(), tmdb_series.to_ascii_lowercase())];
    }
    Vec::new()
}

/// Resolves a batch of source Emby items into [`ResolvedMediaRef`] aligned 1:1
/// with `descriptors`.
///
/// Resolution priority:
/// 1. In-memory `source_item_targets` populated by media imported in this job
/// 2. Persisted `LinlangEmbyImport` marker from a previous import from the same server
/// 3. Remapped physical file path in `media_versions`
/// 4. Local `media_entity_provider_ids` (Movie/Series direct or Season/Episode via parent Series + coordinates)
/// 5. Trusted external `DeferredProviderKey` (ONLY when local DB has no match and canonical key is NOT `entity:*`)
#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_media_batch(
    state: &ApiState,
    source_server_id: &str,
    descriptors: &[SourceMediaDescriptor],
    mappings: &[PathMapping],
    source_item_targets: &HashMap<String, Uuid>,
    source_library_targets: &HashMap<String, Uuid>,
    series_provider_cache: &HashMap<String, Value>,
) -> AppResult<Vec<Option<ResolvedMediaRef>>> {
    if descriptors.is_empty() {
        return Ok(Vec::new());
    }

    let preferred_libraries: HashSet<Uuid> = source_library_targets.values().copied().collect();

    // Collect batch lookup keys only for descriptors not already in `source_item_targets`.
    let mut marker_ids = Vec::new();
    let mut remapped_paths = Vec::new();
    let mut direct_provider_queries = Vec::new();
    let mut tv_series_provider_queries = Vec::new();

    for d in descriptors {
        if source_item_targets.contains_key(&d.source_item_id) {
            continue;
        }
        marker_ids.push(d.source_item_id.clone());
        if let Some(p) = &d.path {
            remapped_paths.push(remap_path(p, mappings));
        }
        match d.item_type.as_str() {
            "Movie" | "Series" => {
                for (prov, ext) in trusted_provider_pairs_from_json(&d.provider_ids) {
                    direct_provider_queries.push((d.item_type.clone(), prov, ext));
                }
            }
            "Season" | "Episode" => {
                let series_pairs = effective_series_provider_pairs(d, series_provider_cache);
                if !series_pairs.is_empty() {
                    let p_idx = if d.item_type == "Season" {
                        None
                    } else {
                        d.parent_index_number
                    };
                    for (prov, ext) in series_pairs {
                        tv_series_provider_queries.push((
                            prov,
                            ext,
                            d.item_type.clone(),
                            p_idx,
                            d.index_number,
                        ));
                    }
                } else {
                    for (prov, ext) in trusted_provider_pairs_from_json(&d.provider_ids) {
                        direct_provider_queries.push((d.item_type.clone(), prov, ext));
                    }
                }
            }
            _ => {}
        }
    }

    marker_ids.sort();
    marker_ids.dedup();
    remapped_paths.sort();
    remapped_paths.dedup();
    direct_provider_queries.sort();
    direct_provider_queries.dedup();
    tv_series_provider_queries.sort();
    tv_series_provider_queries.dedup();

    let (marker_map, path_map, provider_map, tv_children) = tokio::try_join!(
        items::version_candidates_by_emby_import(&state.db, source_server_id, &marker_ids),
        items::version_candidates_by_paths(&state.db, &remapped_paths),
        items::entity_candidates_by_providers(&state.db, &direct_provider_queries),
        items::tv_child_candidates_by_series_providers(&state.db, &tv_series_provider_queries),
    )?;

    type TvChildIndexKey = (String, String, String, Option<i32>, Option<i32>);
    let mut tv_child_index: HashMap<TvChildIndexKey, Vec<&TvChildMigrationCandidate>> =
        HashMap::new();
    for c in &tv_children {
        let p_idx = if c.media_type == "Season" {
            None
        } else {
            c.parent_index_number
        };
        let key = (
            c.series_provider.clone(),
            c.series_external_id.clone(),
            c.media_type.clone(),
            p_idx,
            c.index_number,
        );
        tv_child_index.entry(key).or_default().push(c);
    }

    let mut out = Vec::with_capacity(descriptors.len());
    for d in descriptors {
        let item_trusted = trusted_provider_pairs_from_json(&d.provider_ids);
        // 1. In-memory target from this job
        if let Some(&ver_id) = source_item_targets.get(&d.source_item_id) {
            out.push(Some(ResolvedMediaRef::local_checked(
                ver_id,
                d.item_type.clone(),
                item_trusted,
            )));
            continue;
        }
        // 2. Previous LinlangEmbyImport marker
        if let Some(cands) = marker_map.get(&d.source_item_id)
            && let Some(ver_id) = pick_unambiguous_candidate(
                cands,
                &d.item_type,
                &d.provider_ids,
                &preferred_libraries,
            )
        {
            out.push(Some(ResolvedMediaRef::local_checked(
                ver_id,
                d.item_type.clone(),
                item_trusted,
            )));
            continue;
        }
        // 3. Remapped physical file path
        if let Some(raw_path) = &d.path {
            let remapped = remap_path(raw_path, mappings);
            if let Some(cands) = path_map.get(&remapped)
                && let Some(ver_id) = pick_unambiguous_candidate(
                    cands,
                    &d.item_type,
                    &d.provider_ids,
                    &preferred_libraries,
                )
            {
                out.push(Some(ResolvedMediaRef::local_checked(
                    ver_id,
                    d.item_type.clone(),
                    item_trusted,
                )));
                continue;
            }
        }
        // 4. Local provider lookup
        let mut had_provider_candidates = false;
        let mut local_provider_match = None;
        match d.item_type.as_str() {
            "Movie" | "Series" => {
                let mut combined = Vec::new();
                for (prov, ext) in &item_trusted {
                    if let Some(cands) =
                        provider_map.get(&(d.item_type.clone(), prov.clone(), ext.clone()))
                    {
                        combined.extend(cands.iter().cloned());
                    }
                }
                if !combined.is_empty() {
                    had_provider_candidates = true;
                    local_provider_match = pick_unambiguous_candidate(
                        &combined,
                        &d.item_type,
                        &d.provider_ids,
                        &preferred_libraries,
                    );
                }
            }
            "Season" | "Episode" => {
                let series_pairs = effective_series_provider_pairs(d, series_provider_cache);
                if !series_pairs.is_empty() {
                    let p_idx = if d.item_type == "Season" {
                        None
                    } else {
                        d.parent_index_number
                    };
                    let mut combined: Vec<&TvChildMigrationCandidate> = Vec::new();
                    for (prov, ext) in &series_pairs {
                        let key = (
                            prov.clone(),
                            ext.clone(),
                            d.item_type.clone(),
                            p_idx,
                            d.index_number,
                        );
                        if let Some(cands) = tv_child_index.get(&key) {
                            combined.extend(cands.iter().copied());
                        }
                    }
                    if !combined.is_empty() {
                        had_provider_candidates = true;
                        local_provider_match = pick_unambiguous_tv_child(
                            &combined,
                            &series_pairs,
                            &d.provider_ids,
                            &preferred_libraries,
                        );
                    }
                } else {
                    let mut combined = Vec::new();
                    for (prov, ext) in &item_trusted {
                        if let Some(cands) =
                            provider_map.get(&(d.item_type.clone(), prov.clone(), ext.clone()))
                        {
                            combined.extend(cands.iter().cloned());
                        }
                    }
                    if !combined.is_empty() {
                        had_provider_candidates = true;
                        local_provider_match = pick_unambiguous_candidate(
                            &combined,
                            &d.item_type,
                            &d.provider_ids,
                            &preferred_libraries,
                        );
                    }
                }
            }
            _ => {}
        }
        if let Some(ver_id) = local_provider_match {
            out.push(Some(ResolvedMediaRef::local_checked(
                ver_id,
                d.item_type.clone(),
                item_trusted,
            )));
            continue;
        }
        // If local candidates existed under these providers but were rejected as
        // ambiguous/conflicting, do NOT blindly fall back to writing a deferred key.
        if had_provider_candidates {
            out.push(None);
            continue;
        }

        // 5. No local match: derive trusted external canonical key for deferred attachment.
        let series_pids = d
            .series_id
            .as_ref()
            .and_then(|sid| series_provider_cache.get(sid));
        let deferred = build_deferred_provider_ref(d, series_pids);
        out.push(deferred);
    }

    Ok(out)
}

pub(super) fn build_deferred_provider_ref(
    d: &SourceMediaDescriptor,
    series_pids: Option<&Value>,
) -> Option<ResolvedMediaRef> {
    if !matches!(
        d.item_type.as_str(),
        "Movie" | "Series" | "Season" | "Episode"
    ) {
        return None;
    }
    // For Season/Episode, require valid coordinates (note: Season 0 Specials is valid!)
    // and trusted parent series provider IDs (or direct episode/season external IDs).
    let derived = derive_entity_user_data_keys(
        Uuid::nil(),
        &d.item_type,
        &d.provider_ids,
        series_pids,
        d.parent_index_number,
        d.index_number,
    );
    if is_entity_fallback_key(&derived.canonical_key) {
        return None;
    }
    let item_providers = trusted_provider_pairs_from_json(&d.provider_ids);
    let lookup_providers = match d.item_type.as_str() {
        "Movie" | "Series" => item_providers.clone(),
        "Season" | "Episode" => {
            let from_series = series_pids
                .map(trusted_provider_pairs_from_json)
                .unwrap_or_default();
            if !from_series.is_empty() {
                from_series
            } else if let Some(tmdb_series) = provider_id(&d.provider_ids, "TmdbSeries") {
                vec![("tmdb".to_owned(), tmdb_series.to_ascii_lowercase())]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    Some(ResolvedMediaRef::DeferredProviderKey {
        canonical_key: derived.canonical_key,
        media_type: d.item_type.clone(),
        lookup_providers,
        item_providers,
        parent_index_number: d.parent_index_number,
        index_number: d.index_number,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_provider_ref_derives_season_zero_and_rejects_unidentified() {
        let ep = SourceMediaDescriptor {
            source_item_id: "ep-1".into(),
            item_type: "Episode".into(),
            path: Some("/media/Show/Specials/S00E01.mkv".into()),
            provider_ids: json!({}),
            series_id: Some("series-1".into()),
            parent_index_number: Some(0),
            index_number: Some(1),
        };
        let series_pids = json!({ "Tmdb": "1396" });
        let r = build_deferred_provider_ref(&ep, Some(&series_pids)).unwrap();
        assert!(matches!(
            r,
            ResolvedMediaRef::DeferredProviderKey { canonical_key, .. }
            if canonical_key == "episode:tmdb:1396:s0:e1"
        ));

        // Unidentified home video must NOT produce a synthetic `entity:*` key.
        let home = SourceMediaDescriptor {
            source_item_id: "v-1".into(),
            item_type: "Movie".into(),
            path: Some("/media/home.mp4".into()),
            provider_ids: json!({}),
            series_id: None,
            parent_index_number: None,
            index_number: None,
        };
        assert!(build_deferred_provider_ref(&home, None).is_none());
    }

    #[test]
    fn candidate_selection_detects_provider_conflicts_and_cross_library_ambiguity() {
        let lib_a = Uuid::new_v4();
        let lib_b = Uuid::new_v4();
        let v1 = Uuid::new_v4();
        let v2 = Uuid::new_v4();
        let cands = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: Uuid::new_v4(),
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: Uuid::new_v4(),
                library_id: lib_b,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:200".into(),
                provider_ids: json!({ "Tmdb": "200" }),
            },
        ];
        // Ambiguous keys across libraries with no matching provider preference -> None
        assert!(pick_unambiguous_candidate(&cands, "Movie", &json!({}), &HashSet::new()).is_none());
        // Source provider Tmdb=100 conflicts with v2 (Tmdb=200), uniquely selects v1
        assert_eq!(
            pick_unambiguous_candidate(&cands, "Movie", &json!({ "Tmdb": "100" }), &HashSet::new()),
            Some(v1)
        );
        // Same canonical key across two libraries prefers migrated library
        let same_udk = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: Uuid::new_v4(),
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: Uuid::new_v4(),
                library_id: lib_b,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Tmdb": "100" }),
            },
        ];
        assert_eq!(
            pick_unambiguous_candidate(
                &same_udk,
                "Movie",
                &json!({ "Tmdb": "100" }),
                &HashSet::from([lib_b])
            ),
            Some(v2)
        );
    }

    #[test]
    fn cross_library_different_udk_is_not_disambiguated_by_broad_preferred_libraries() {
        let lib_a = Uuid::new_v4();
        let lib_b = Uuid::new_v4();
        let v1 = Uuid::new_v4();
        let v2 = Uuid::new_v4();
        // Two libraries share the same IMDb ID but carry different TMDB IDs (distinct UDKs).
        // Even though `lib_a` was previously migrated (`preferred_libraries`), an item carrying
        // only IMDb ID has no evidence pointing to `lib_a` vs `lib_b` and MUST be skipped.
        let cands = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: Uuid::new_v4(),
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Imdb": "tt0111161", "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: Uuid::new_v4(),
                library_id: lib_b,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:200".into(),
                provider_ids: json!({ "Imdb": "tt0111161", "Tmdb": "200" }),
            },
        ];
        assert!(
            pick_unambiguous_candidate(
                &cands,
                "Movie",
                &json!({ "Imdb": "tt0111161" }),
                &HashSet::from([lib_a])
            )
            .is_none(),
            "broad preferred_libraries must not resolve conflicting UDKs across libraries"
        );
    }
}
