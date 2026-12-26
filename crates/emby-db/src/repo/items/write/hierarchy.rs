use super::*;

/// Surgically update an Episode entity's TV hierarchy pointers and managed
/// hierarchy `extra_data` keys (`SeriesName`, `SeasonName`) while strictly
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeStructureUpdate {
    /// Hierarchy and managed display labels were already up to date.
    Unchanged,
    /// Only managed display labels (`SeriesName` / `SeasonName`) changed.
    LabelsOnly,
    /// Logical Episode coordinates (`series_id` / `season` / `episode`) changed:
    /// shared entities were detached into a fresh provisional entity and single
    /// entities had stale provider bindings cleared, so the scanner MUST queue
    /// this version for fresh metadata scraping.
    IdentityReset,
}

/// Surgically update an Episode entity's TV hierarchy pointers and managed
/// hierarchy `extra_data` keys (`SeriesName`, `SeasonName`) while strictly
/// obeying the global bottom-up lock hierarchy (including parent/series/season
/// FK `media_versions` locks before presentations and entities).
#[allow(clippy::too_many_arguments)]
pub async fn update_tv_episode_structure(
    pool: &PgPool,
    id: i64,
    parent_id: i64,
    series_id: i64,
    season_id: i64,
    index_number: Option<i32>,
    parent_index_number: Option<i32>,
    managed_extra_patch: &JsonValue,
) -> AppResult<EpisodeStructureUpdate> {
    const MANAGED_HIERARCHY_KEYS: [&str; 2] = ["SeriesName", "SeasonName"];
    let patch_obj = if let Some(obj) = managed_extra_patch.as_object() {
        let mut filtered = serde_json::Map::new();
        for key in MANAGED_HIERARCHY_KEYS {
            if let Some(val) = obj.get(key) {
                filtered.insert(key.to_string(), val.clone());
            }
        }
        JsonValue::Object(filtered)
    } else {
        serde_json::json!({})
    };

    for _attempt in 0..4 {
        let mut tx = pool.begin().await?;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM media_versions WHERE id = $1)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            tx.commit().await?;
            return Ok(EpisodeStructureUpdate::Unchanged);
        }
        // Obey global lock hierarchy:
        // Tier 1 advisory -> Tier 2a mixed versions (Episode siblings FOR UPDATE +
        // old & new parent/series/season FK versions FOR SHARE in ONE ascending ID
        // pass so `create_provisional_entity` / `UPDATE media_entities` FK checks
        // never invert lock order!) -> Tier 2b presentations -> Tier 2c entity.
        let (presentation_id, _, _, _) = lock_version_scope_advisory(&mut tx, id).await?;
        let mut entity_id = required_entity_id_for_version_tx(&mut tx, id).await?;
        let candidate_siblings: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM media_versions WHERE entity_id = $1 OR presentation_id = $2",
        )
        .bind(entity_id)
        .bind(presentation_id)
        .fetch_all(&mut *tx)
        .await?;
        let existing_fk_parents: Option<(Option<i64>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT parent_id, series_id, season_id FROM media_entities WHERE id = $1",
        )
        .bind(entity_id)
        .fetch_optional(&mut *tx)
        .await?;
        let mut share_only_parents = vec![parent_id, series_id, season_id];
        if let Some((old_parent, old_series, old_season)) = existing_fk_parents {
            share_only_parents.extend([old_parent, old_series, old_season].into_iter().flatten());
        }
        let locked_versions =
            lock_versions_ordered_mixed(&mut tx, &candidate_siblings, &share_only_parents).await?;
        let sibling_set: std::collections::HashSet<i64> = candidate_siblings.into_iter().collect();
        let sibling_versions: Vec<(i64, i64)> = locked_versions
            .into_iter()
            .filter(|(vid, _)| sibling_set.contains(vid))
            .collect();
        let mut presentation_ids: Vec<i64> = sibling_versions.iter().map(|(_, p)| *p).collect();
        presentation_ids.push(presentation_id);
        lock_presentations_ordered(&mut tx, &presentation_ids).await?;
        entity_id = required_entity_id_for_version_tx(&mut tx, id).await?;
        lock_entities_ordered(&mut tx, &[entity_id]).await?;

        // Post-lock verification: if a concurrent attach/split added or removed
        // a sibling version sharing `entity_id` while we acquired Tier 2 locks,
        // roll back cleanly and retry against the fresh membership set.
        let live_siblings: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM media_versions WHERE entity_id = $1 OR presentation_id = $2",
        )
        .bind(entity_id)
        .bind(presentation_id)
        .fetch_all(&mut *tx)
        .await?;
        let live_sibling_set: std::collections::HashSet<i64> = live_siblings.into_iter().collect();
        if live_sibling_set != sibling_set {
            tx.rollback().await?;
            continue;
        }

        type EpisodeCoordsAndSearchRow = (
            String,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i32>,
            Option<i32>,
            String,
            Option<String>,
            Option<String>,
            JsonValue,
        );
        let current_coords: EpisodeCoordsAndSearchRow = sqlx::query_as(
            r#"SELECT type, parent_id, series_id, season_id, index_number, parent_index_number,
                      name, original_title, sort_name, extra_data
               FROM media_entities WHERE id = $1"#,
        )
        .bind(entity_id)
        .fetch_one(&mut *tx)
        .await?;
        let coords_changed = current_coords.0 != "Episode"
            || current_coords.1 != Some(parent_id)
            || current_coords.2 != Some(series_id)
            || current_coords.3 != Some(season_id)
            || current_coords.4 != index_number
            || current_coords.5 != parent_index_number;
        let detached_provisional = coords_changed && sibling_versions.len() > 1;

        // When this physical file's Episode coordinates or parent Series changed:
        // - If shared with other versions, detach ONLY this version into a fresh
        //   provisional entity (already clean with `provider_ids = {}`).
        // - If singleton, clear stale provider bindings from the previous Episode
        //   in place so E02 never retains E01's normalized TMDB/TVDB identity.
        if coords_changed {
            if sibling_versions.len() > 1 {
                let same_presentation_count = sibling_versions
                    .iter()
                    .filter(|(_, p)| *p == presentation_id)
                    .count();
                if same_presentation_count > 1 {
                    let (_, new_entity_id) = split_version_into_singleton_presentation(
                        &mut tx,
                        id,
                        presentation_id,
                        entity_id,
                    )
                    .await?;
                    entity_id = new_entity_id;
                } else {
                    let new_entity_id = create_provisional_entity(&mut tx, entity_id).await?;
                    let _ = move_presentation_to_entity(
                        &mut tx,
                        presentation_id,
                        entity_id,
                        new_entity_id,
                    )
                    .await?;
                    entity_id = new_entity_id;
                }
            } else {
                clear_entity_provider_identity_tx(&mut tx, entity_id).await?;
            }
        }

        let base_extra = if detached_provisional {
            &JsonValue::Null
        } else {
            &current_coords.9
        };
        let effective_original_title = if detached_provisional {
            None
        } else {
            current_coords.7.as_deref()
        };
        let next_extra_data =
            merge_entity_extra_data(base_extra, Some(&patch_obj), &MANAGED_HIERARCHY_KEYS);
        let labels_or_row_updated = coords_changed || current_coords.9 != next_extra_data;

        if labels_or_row_updated {
            let (search_text, pinyin_sort_name) =
                crate::repo::search_index::entity_search_and_sort_keys(
                    &current_coords.6,
                    effective_original_title,
                    current_coords.8.as_deref(),
                    &next_extra_data,
                );
            sqlx::query(
                r#"UPDATE media_entities SET
                       type = 'Episode',
                       parent_id = $2,
                       series_id = $3,
                       season_id = $4,
                       index_number = $5,
                       parent_index_number = $6,
                       extra_data = $7,
                       search_text = $8,
                       pinyin_sort_name = $9,
                       date_modified = NOW()
                   WHERE id = $1"#,
            )
            .bind(entity_id)
            .bind(parent_id)
            .bind(series_id)
            .bind(season_id)
            .bind(index_number)
            .bind(parent_index_number)
            .bind(&next_extra_data)
            .bind(&search_text)
            .bind(&pinyin_sort_name)
            .execute(&mut *tx)
            .await?;

            let sync_mode = if coords_changed {
                KeySyncMode::Reidentify
            } else {
                KeySyncMode::Enrich
            };
            sync_locked_entities_user_data_keys(
                &mut tx,
                &[entity_id],
                &KeySyncExtra::default(),
                sync_mode,
            )
            .await?;
        }
        tx.commit().await?;
        if coords_changed {
            return Ok(EpisodeStructureUpdate::IdentityReset);
        } else if labels_or_row_updated {
            return Ok(EpisodeStructureUpdate::LabelsOnly);
        } else {
            return Ok(EpisodeStructureUpdate::Unchanged);
        }
    }

    Err(AppError::InternalError(
        "Episode version membership changed repeatedly while updating hierarchy structure".into(),
    ))
}
