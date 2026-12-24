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
        CandidateSelection, MigrationTarget, ResolvedMediaRef, derive_entity_user_data_keys,
        has_trusted_provider_conflict, is_entity_fallback_key, migration_targets_for_versions,
        select_unambiguous_candidate, trusted_provider_pairs_from_json,
    },
};
use serde_json::Value;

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

/// A unique selection guarantees that all eligible versions share this key.
fn select_local<'a>(
    candidates: impl Iterator<Item = (i64, Option<i64>, &'a str)>,
    preferred_libraries: &HashSet<i64>,
) -> Option<(i64, String)> {
    let mut candidates = candidates.peekable();
    let key = candidates.peek()?.2;
    match select_unambiguous_candidate(candidates, Some(preferred_libraries)) {
        CandidateSelection::Unique(id) => Some((id, key.to_owned())),
        CandidateSelection::Empty | CandidateSelection::Ambiguous => None,
    }
}

fn pick_unambiguous_candidate(
    candidates: &[MigrationMediaCandidate],
    expected_type: &str,
    source_providers: &Value,
    preferred_libraries: &HashSet<i64>,
) -> Option<(i64, String)> {
    let expected_pairs = trusted_provider_pairs_from_json(source_providers);
    let filtered = candidates
        .iter()
        .filter(|c| {
            c.media_type.eq_ignore_ascii_case(expected_type)
                && !has_trusted_provider_conflict(&expected_pairs, &c.provider_ids)
        })
        .map(|c| (c.version_id, Some(c.library_id), c.user_data_key.as_str()));
    select_local(filtered, preferred_libraries)
}

fn pick_unambiguous_tv_child(
    candidates: &[&TvChildMigrationCandidate],
    source_series_pairs: &[(String, String)],
    source_child_providers: &Value,
    preferred_libraries: &HashSet<i64>,
) -> Option<(i64, String)> {
    let child_pairs = trusted_provider_pairs_from_json(source_child_providers);
    let filtered = candidates
        .iter()
        .copied()
        .filter(|c| {
            !has_trusted_provider_conflict(source_series_pairs, &c.series_provider_ids)
                && !has_trusted_provider_conflict(&child_pairs, &c.provider_ids)
        })
        .map(|c| (c.version_id, Some(c.library_id), c.user_data_key.as_str()));
    select_local(filtered, preferred_libraries)
}

/// Resolves parent Series trusted provider pairs for a Season/Episode,
/// preferring the parent Series object and falling back to the child's own
/// `TmdbSeries` tag (matching `derive_entity_user_data_keys`).
fn series_provider_pairs_from_value(
    item_provider_ids: &Value,
    series_pids: Option<&Value>,
) -> Vec<(String, String)> {
    if let Some(pairs) = series_pids.map(trusted_provider_pairs_from_json)
        && !pairs.is_empty()
    {
        return pairs;
    }
    if let Some(tmdb_series) = provider_id(item_provider_ids, "TmdbSeries") {
        return vec![("tmdb".to_owned(), tmdb_series.to_ascii_lowercase())];
    }
    Vec::new()
}

fn effective_series_provider_pairs(
    d: &SourceMediaDescriptor,
    series_provider_cache: &HashMap<String, Value>,
) -> Vec<(String, String)> {
    let series_pids = d
        .series_id
        .as_ref()
        .and_then(|sid| series_provider_cache.get(sid));
    series_provider_pairs_from_value(&d.provider_ids, series_pids)
}

type DirectKey = (String, String, String);
type TvChildKey = (String, String, String, Option<i32>, Option<i32>);

fn tv_child_key(
    provider: String,
    external_id: String,
    media_type: &str,
    parent_index: Option<i32>,
    index: Option<i32>,
) -> TvChildKey {
    let season = if media_type == "Season" {
        None
    } else {
        parent_index
    };
    (provider, external_id, media_type.to_owned(), season, index)
}

impl SourceMediaDescriptor {
    fn provider_queries(
        &self,
        cache: &HashMap<String, Value>,
    ) -> (Vec<DirectKey>, Vec<TvChildKey>) {
        if !matches!(
            self.item_type.as_str(),
            "Movie" | "Series" | "Season" | "Episode"
        ) {
            return (Vec::new(), Vec::new());
        }
        let mut children = Vec::new();
        if matches!(self.item_type.as_str(), "Season" | "Episode") {
            children = effective_series_provider_pairs(self, cache)
                .into_iter()
                .map(|(p, id)| {
                    tv_child_key(
                        p,
                        id,
                        &self.item_type,
                        self.parent_index_number,
                        self.index_number,
                    )
                })
                .collect();
        }
        if !children.is_empty() {
            return (Vec::new(), children);
        }
        let direct = trusted_provider_pairs_from_json(&self.provider_ids)
            .into_iter()
            .map(|(p, id)| (self.item_type.clone(), p, id))
            .collect();
        (direct, Vec::new())
    }
}

enum Selection {
    Cached(i64),
    Matched(i64, String),
    Absent,
    Rejected,
}

impl Selection {
    fn version_id(&self) -> Option<i64> {
        match self {
            Self::Cached(id) | Self::Matched(id, _) => Some(*id),
            Self::Absent | Self::Rejected => None,
        }
    }

    fn resolve(
        self,
        d: &SourceMediaDescriptor,
        cache: &HashMap<String, Value>,
        targets: &HashMap<i64, MigrationTarget>,
    ) -> Option<ResolvedMediaRef> {
        let series = d.series_id.as_ref().and_then(|id| cache.get(id));
        let target = match self {
            Self::Absent => return build_deferred_provider_ref(d, series),
            Self::Rejected => return None,
            Self::Cached(id) => targets.get(&id)?,
            // Reject a move between candidate selection and the bulk snapshot.
            Self::Matched(id, key) => targets.get(&id).filter(|t| t.user_data_key == key)?,
        };
        Some(ResolvedMediaRef::local_target(
            target.clone(),
            d.item_type.clone(),
            trusted_provider_pairs_from_json(&d.provider_ids),
            series_provider_pairs_from_value(&d.provider_ids, series),
            d.parent_index_number,
            d.index_number,
        ))
    }
}

struct CandidateIndex<'a> {
    markers: HashMap<String, Vec<MigrationMediaCandidate>>,
    paths: HashMap<String, Vec<MigrationMediaCandidate>>,
    providers: HashMap<DirectKey, Vec<MigrationMediaCandidate>>,
    children: HashMap<TvChildKey, Vec<&'a TvChildMigrationCandidate>>,
    preferred: HashSet<i64>,
}

impl CandidateIndex<'_> {
    fn select(
        &self,
        d: &SourceMediaDescriptor,
        mappings: &[PathMapping],
        cache: &HashMap<String, Value>,
    ) -> Selection {
        let pick = |candidates: &[MigrationMediaCandidate]| {
            pick_unambiguous_candidate(candidates, &d.item_type, &d.provider_ids, &self.preferred)
        };
        if let Some(candidates) = self.markers.get(&d.source_item_id)
            && let Some((id, key)) = pick(candidates)
        {
            return Selection::Matched(id, key);
        }
        if let Some(path) = &d.path
            && let Some(candidates) = self.paths.get(&remap_path(path, mappings))
            && let Some((id, key)) = pick(candidates)
        {
            return Selection::Matched(id, key);
        }

        let (direct, children) = d.provider_queries(cache);
        let matched = if children.is_empty() {
            let candidates: Vec<_> = direct
                .iter()
                .filter_map(|key| self.providers.get(key))
                .flatten()
                .cloned()
                .collect();
            if candidates.is_empty() {
                return Selection::Absent;
            }
            pick(&candidates)
        } else {
            let candidates: Vec<_> = children
                .iter()
                .filter_map(|key| self.children.get(key))
                .flatten()
                .copied()
                .collect();
            if candidates.is_empty() {
                return Selection::Absent;
            }
            pick_unambiguous_tv_child(
                &candidates,
                &effective_series_provider_pairs(d, cache),
                &d.provider_ids,
                &self.preferred,
            )
        };
        // An ambiguous or conflicting provider hit cannot be deferred.
        match matched {
            Some((id, key)) => Selection::Matched(id, key),
            None => Selection::Rejected,
        }
    }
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
    state: &AppState,
    source_server_id: &str,
    descriptors: &[SourceMediaDescriptor],
    mappings: &[PathMapping],
    source_item_targets: &HashMap<String, i64>,
    source_library_targets: &HashMap<String, i64>,
    series_provider_cache: &HashMap<String, Value>,
) -> AppResult<Vec<Option<ResolvedMediaRef>>> {
    if descriptors.is_empty() {
        return Ok(Vec::new());
    }

    let preferred_libraries: HashSet<i64> = source_library_targets.values().copied().collect();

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
        let (direct, children) = d.provider_queries(series_provider_cache);
        direct_provider_queries.extend(direct);
        tv_series_provider_queries.extend(children);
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

    let mut index = CandidateIndex {
        markers: marker_map,
        paths: path_map,
        providers: provider_map,
        children: HashMap::new(),
        preferred: preferred_libraries,
    };
    for c in &tv_children {
        let key = tv_child_key(
            c.series_provider.clone(),
            c.series_external_id.clone(),
            &c.media_type,
            c.parent_index_number,
            c.index_number,
        );
        index.children.entry(key).or_default().push(c);
    }

    let selections: Vec<_> = descriptors
        .iter()
        .map(|d| match source_item_targets.get(&d.source_item_id) {
            Some(&id) => Selection::Cached(id),
            None => index.select(d, mappings, series_provider_cache),
        })
        .collect();
    let ids: Vec<_> = selections
        .iter()
        .filter_map(Selection::version_id)
        .collect();
    let targets = migration_targets_for_versions(&state.db, &ids).await?;
    Ok(selections
        .into_iter()
        .zip(descriptors)
        .map(|(selection, d)| selection.resolve(d, series_provider_cache, &targets))
        .collect())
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
        0,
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
        "Season" | "Episode" => series_provider_pairs_from_value(&d.provider_ids, series_pids),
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
        let r = build_deferred_provider_ref(&ep, Some(&series_pids));
        assert!(matches!(
            r,
            Some(ResolvedMediaRef::DeferredProviderKey { canonical_key, .. })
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
        let lib_a = 10_i64;
        let lib_b = 11_i64;
        let v1 = 101_i64;
        let v2 = 102_i64;
        let cands = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: 201,
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: 202,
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
            Some((v1, "movie:tmdb:100".into()))
        );
        // Same canonical key across two libraries prefers migrated library
        let same_udk = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: 203,
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: 204,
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
            Some((v2, "movie:tmdb:100".into()))
        );
    }

    #[test]
    fn cross_library_different_udk_is_not_disambiguated_by_broad_preferred_libraries() {
        let lib_a = 10_i64;
        let lib_b = 11_i64;
        let v1 = 101_i64;
        let v2 = 102_i64;
        // Two libraries share the same IMDb ID but carry different TMDB IDs (distinct UDKs).
        // Even though `lib_a` was previously migrated (`preferred_libraries`), an item carrying
        // only IMDb ID has no evidence pointing to `lib_a` vs `lib_b` and MUST be skipped.
        let cands = vec![
            MigrationMediaCandidate {
                version_id: v1,
                entity_id: 205,
                library_id: lib_a,
                media_type: "Movie".into(),
                user_data_key: "movie:tmdb:100".into(),
                provider_ids: json!({ "Imdb": "tt0111161", "Tmdb": "100" }),
            },
            MigrationMediaCandidate {
                version_id: v2,
                entity_id: 206,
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
