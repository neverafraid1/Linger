use super::*;

/// Persist metadata and return the version that remains addressable after
/// identity resolution. For normal files this is `id`; a duplicate synthetic
/// Series/Season is collapsed into the canonical hierarchy version.
pub async fn update_metadata(pool: &PgPool, id: i64, row: &MediaItemUpdate) -> AppResult<i64> {
    let write = update_metadata_with_status(pool, id, row, false).await?;
    Ok(write.version_id)
}

impl MediaItemUpdate {
    /// Finalizing imported items must honor locks on both a direct target
    /// and a survivor selected under canonical provider locks.
    pub async fn apply_migration(
        &self,
        pool: &PgPool,
        id: i64,
        _hierarchy: bool,
    ) -> AppResult<MigrationWrite> {
        update_metadata_with_status(pool, id, self, true).await
    }
}

pub(super) async fn update_metadata_with_status(
    pool: &PgPool,
    id: i64,
    row: &MediaItemUpdate,
    abort_if_source_locked: bool,
) -> AppResult<MigrationWrite> {
    let community_rating = normalized_community_rating(row.community_rating);
    let provider_ids_obj = row.provider_ids.as_ref().filter(|v| v.is_object());
    let image_tags_obj = row.image_tags.as_ref().filter(|v| v.is_object());
    let backdrop_arr = row.backdrop_image_tags.as_ref().filter(|v| v.is_array());
    let people_arr = row.people.as_ref().filter(|v| v.is_array());
    let genres_arr = row.genres.as_ref().filter(|v| v.is_array());
    let studios_arr = row.studios.as_ref().filter(|v| v.is_array());
    let tags_arr = row.tags.as_ref().filter(|v| v.is_array());
    let external_urls_arr = row.external_urls.as_ref().filter(|v| v.is_array());
    let remote_trailers_arr = row.remote_trailers.as_ref().filter(|v| v.is_array());
    let locked_fields_arr = row.locked_fields.as_ref().filter(|v| v.is_array());

    let mut is_locked = row.is_locked;
    let mut tmdb_collection_id = non_empty_trimmed(row.tmdb_collection_id.as_deref());
    let mut tmdb_collection_name = non_empty_trimmed(row.tmdb_collection_name.as_deref());
    let cleaned_extra_data = row
        .extra_data
        .as_ref()
        .filter(|v| v.is_object())
        .and_then(|v| {
            let mut cloned = v.clone();
            if let Some(obj) = cloned.as_object_mut() {
                if let Some(lock) = obj.remove("LockData").and_then(|val| val.as_bool())
                    && is_locked.is_none()
                {
                    is_locked = Some(lock);
                }
                if let Some(cid) = obj
                    .remove("TmdbCollectionId")
                    .and_then(|val| val.as_str().map(str::to_string))
                    && tmdb_collection_id.is_none()
                {
                    tmdb_collection_id = non_empty_trimmed(Some(&cid));
                }
                if let Some(cname) = obj
                    .remove("TmdbCollectionName")
                    .and_then(|val| val.as_str().map(str::to_string))
                    && tmdb_collection_name.is_none()
                {
                    tmdb_collection_name = non_empty_trimmed(Some(&cname));
                }
                for key in STRIPPED_ENTITY_EXTRA_KEYS {
                    obj.remove(key);
                }
                if obj.is_empty() {
                    return None;
                }
            }
            Some(cloned)
        });

    let replace_provider_ids = row.replace_provider_ids && provider_ids_obj.is_some();
    let will_sync_key = provider_ids_obj.is_some()
        || row.index_number.is_some()
        || row.parent_index_number.is_some();

    for _attempt in 0..4 {
        let mut transaction = pool.begin().await?;
        let canonical = match canonical_entity_for_version_with_options(
            &mut transaction,
            id,
            provider_ids_obj,
            CanonicalResolveOptions {
                replace_provider_ids,
                write_provider_bindings: true,
                will_sync_key,
                abort_if_source_locked,
                ..Default::default()
            },
        )
        .await?
        {
            CanonicalResolution::Resolved(canonical) => canonical,
            CanonicalResolution::TargetChanged => {
                transaction.rollback().await?;
                continue;
            }
            CanonicalResolution::SourceLocked(entity_id) => {
                transaction.rollback().await?;
                return Ok(MigrationWrite::preserved(id, entity_id));
            }
        };
        let entity_id = canonical.entity_id;
        let canonical_provider_ids = canonical.provider_ids.as_ref().filter(|v| v.is_object());
        // When manual Identify redirects a source item onto an already-existing
        // canonical entity, never overwrite/shrink that target entity's full
        // provider_ids (and never mutate a locked target entity at all!).
        let effective_replace_provider_ids =
            replace_provider_ids && !canonical.redirected_to_existing_entity;
        let preserved_locked_target =
            canonical.redirected_to_existing_entity && canonical.target_is_locked;
        if !preserved_locked_target {
            let current: Option<(String, Option<String>, Option<String>, JsonValue)> =
                sqlx::query_as(
                    "SELECT name, original_title, sort_name, extra_data FROM media_entities WHERE id = $1",
                )
                .bind(entity_id)
                .fetch_optional(&mut *transaction)
                .await?;
            if let Some((cur_name, cur_original_title, cur_sort_name, cur_extra_data)) = current {
                let next_name = row.name.as_deref().unwrap_or(&cur_name);
                let next_original_title = row
                    .original_title
                    .as_deref()
                    .or(cur_original_title.as_deref());
                let next_sort_name = row.sort_name.as_deref().or(cur_sort_name.as_deref());
                let next_extra_data = if cleaned_extra_data.is_some() || !cur_extra_data.is_object()
                {
                    merge_entity_extra_data(&cur_extra_data, cleaned_extra_data.as_ref(), &[])
                } else {
                    cur_extra_data
                };
                let (search_text, pinyin_sort_name) =
                    crate::repo::search_index::entity_search_and_sort_keys(
                        next_name,
                        next_original_title,
                        next_sort_name,
                        &next_extra_data,
                    );
                sqlx::query(
                    r#"UPDATE media_entities SET
               name = COALESCE($2, name),
               original_title = COALESCE($3, original_title),
               sort_name = COALESCE($4, sort_name),
               overview = COALESCE($5, overview),
               tagline = COALESCE($6, tagline),
               production_year = CASE WHEN $28 THEN NULL ELSE COALESCE($7, production_year) END,
               community_rating = CASE WHEN $29 THEN NULL ELSE COALESCE($8, community_rating) END,
               official_rating = COALESCE($9, official_rating),
               premiere_date = COALESCE($10, premiere_date),
               provider_ids = CASE
                   WHEN $11::jsonb IS NULL THEN provider_ids
                   WHEN $30 THEN $11::jsonb
                   ELSE (
                       CASE WHEN jsonb_typeof(COALESCE(provider_ids, '{}'::jsonb)) = 'object'
                            THEN COALESCE(provider_ids, '{}'::jsonb)
                            ELSE '{}'::jsonb
                       END
                   ) || $11::jsonb
               END,
               image_tags = COALESCE($12, image_tags),
               backdrop_image_tags = COALESCE($13, backdrop_image_tags),
               people = COALESCE($14, people),
               genres = COALESCE($15, genres),
               studios = COALESCE($16, studios),
               tags = COALESCE($17, tags),
               end_date = COALESCE($18, end_date),
               extra_data = $19,
               index_number = COALESCE($20, index_number),
               parent_index_number = COALESCE($21, parent_index_number),
               external_urls = COALESCE($22, external_urls),
               remote_trailers = COALESCE($23, remote_trailers),
               locked_fields = COALESCE($24, locked_fields),
               is_locked = COALESCE($25, is_locked),
               tmdb_collection_id = COALESCE($26, tmdb_collection_id),
               tmdb_collection_name = COALESCE($27, tmdb_collection_name),
               search_text = $31,
               pinyin_sort_name = $32,
               date_modified = NOW()
           WHERE id = $1"#,
                )
                .bind(entity_id)
                .bind(&row.name)
                .bind(&row.original_title)
                .bind(&row.sort_name)
                .bind(&row.overview)
                .bind(&row.tagline)
                .bind(row.production_year)
                .bind(community_rating)
                .bind(&row.official_rating)
                .bind(row.premiere_date)
                .bind(canonical_provider_ids)
                .bind(image_tags_obj)
                .bind(backdrop_arr)
                .bind(people_arr)
                .bind(genres_arr)
                .bind(studios_arr)
                .bind(tags_arr)
                .bind(row.end_date)
                .bind(&next_extra_data)
                .bind(row.index_number)
                .bind(row.parent_index_number)
                .bind(external_urls_arr)
                .bind(remote_trailers_arr)
                .bind(locked_fields_arr)
                .bind(is_locked)
                .bind(&tmdb_collection_id)
                .bind(&tmdb_collection_name)
                .bind(row.clear_production_year)
                .bind(row.clear_community_rating)
                .bind(effective_replace_provider_ids)
                .bind(&search_text)
                .bind(&pinyin_sort_name)
                .execute(&mut *transaction)
                .await?;
            }
        }

        if will_sync_key || canonical.key_sync_extra.has_pending_work() {
            sync_canonical_keys_in_tx(&mut transaction, &canonical, replace_provider_ids).await?;
        }

        if let Some(run_time_ticks) = row.run_time_ticks
            && (!preserved_locked_target || canonical.version_id == id)
        {
            sqlx::query(
                "UPDATE media_versions SET run_time_ticks = $2, date_modified = NOW() WHERE id = $1",
            )
            .bind(canonical.version_id)
            .bind(run_time_ticks)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        return Ok(MigrationWrite {
            version_id: canonical.version_id,
            entity_id,
            created: false,
            preserved_locked_target,
        });
    }

    Err(AppError::InternalError(
        "Canonical entity target changed repeatedly while updating metadata".into(),
    ))
}

/// Atomically apply manual remote-search identification in ONE transaction:
/// verifies `is_locked = FALSE`, resets the source entity (+ unlocked Series
/// descendants & `remote_episode_catalog` when identifying a Series), binds or
/// redirects onto the newly chosen `provider_ids`, and synchronizes
/// `user_data_key` without leaking old source state.
///
/// Returns `Ok(None)` if the source entity is locked (no changes committed);
/// otherwise returns `Ok(Some((canonical_version_id, unlocked_descendant_ids)))`.
pub async fn apply_manual_identification(
    pool: &PgPool,
    id: i64,
    provider_ids: &JsonValue,
) -> AppResult<Option<(i64, Vec<i64>)>> {
    if !provider_ids.is_object() {
        return Err(AppError::ValidationError(
            "provider_ids must be a JSON object".into(),
        ));
    }

    for _attempt in 0..4 {
        let mut transaction = pool.begin().await?;
        let canonical = match canonical_entity_for_version_with_options(
            &mut transaction,
            id,
            Some(provider_ids),
            CanonicalResolveOptions {
                replace_provider_ids: true,
                write_provider_bindings: true,
                will_sync_key: true,
                expected_target: None,
                abort_if_source_locked: true,
                reset_before_identify: true,
            },
        )
        .await?
        {
            CanonicalResolution::Resolved(canonical) => canonical,
            CanonicalResolution::TargetChanged => {
                transaction.rollback().await?;
                continue;
            }
            CanonicalResolution::SourceLocked(_) => {
                transaction.rollback().await?;
                return Ok(None);
            }
        };

        let entity_id = canonical.entity_id;
        let canonical_provider_ids = canonical.provider_ids.as_ref().filter(|v| v.is_object());
        let effective_replace_provider_ids = !canonical.redirected_to_existing_entity;
        if !(canonical.redirected_to_existing_entity && canonical.target_is_locked)
            && let Some(pids) = canonical_provider_ids
        {
            sqlx::query(
                r#"UPDATE media_entities
                      SET provider_ids = CASE
                              WHEN $3 THEN $2::jsonb
                              ELSE (
                                  CASE WHEN jsonb_typeof(COALESCE(provider_ids, '{}'::jsonb)) = 'object'
                                       THEN COALESCE(provider_ids, '{}'::jsonb)
                                       ELSE '{}'::jsonb
                                  END
                              ) || $2::jsonb
                          END,
                          date_modified = NOW()
                    WHERE id = $1"#,
            )
            .bind(entity_id)
            .bind(pids)
            .bind(effective_replace_provider_ids)
            .execute(&mut *transaction)
            .await?;
        }

        sync_canonical_keys_in_tx(&mut transaction, &canonical, true).await?;

        transaction.commit().await?;
        return Ok(Some((
            canonical.version_id,
            canonical.unlocked_descendant_representative_ids,
        )));
    }

    Err(AppError::InternalError(
        "Canonical entity target changed repeatedly while applying manual identification".into(),
    ))
}

/// Clear a version presentation's scraped provider identity before an
/// intentional title-based re-identification.
///
/// Metadata entities may be shared by multiple physical presentations. In
/// that case detach only the current presentation first, so repairing one
/// scanner grouping cannot erase another directory's trusted identity.
pub async fn reset_provider_identity_for_version(pool: &PgPool, id: i64) -> AppResult<bool> {
    let LockedReset {
        mut transaction,
        presentation_id,
        mut entity_id,
        descendant_ids,
    } = lock_reset_source(pool, id).await?;
    let (extra_data, production_year, locked): (JsonValue, Option<i32>, bool) = sqlx::query_as(
        "SELECT extra_data, production_year, is_locked FROM media_entities WHERE id = $1",
    )
    .bind(entity_id)
    .fetch_one(&mut *transaction)
    .await?;

    if locked {
        transaction.commit().await?;
        return Ok(false);
    }
    let shared_elsewhere = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM media_versions other
                WHERE other.entity_id = $1
                  AND other.presentation_id <> $2
           )"#,
    )
    .bind(entity_id)
    .bind(presentation_id)
    .fetch_one(&mut *transaction)
    .await?;
    if shared_elsewhere {
        let provisional_entity_id = create_provisional_entity(&mut transaction, entity_id).await?;
        sqlx::query(
            r#"UPDATE media_entities
                  SET extra_data = $2,
                      production_year = $3,
                      date_modified = NOW()
                WHERE id = $1"#,
        )
        .bind(provisional_entity_id)
        .bind(extra_data)
        .bind(production_year)
        .execute(&mut *transaction)
        .await?;
        let _ = move_presentation_to_entity(
            &mut transaction,
            presentation_id,
            entity_id,
            provisional_entity_id,
        )
        .await?;
        entity_id = provisional_entity_id;
    }

    clear_entity_provider_identity_tx(&mut transaction, entity_id).await?;
    let mut entities_to_sync = vec![entity_id];
    entities_to_sync.extend(descendant_ids);
    entities_to_sync.sort_unstable();
    entities_to_sync.dedup();
    sync_locked_entities_user_data_keys(
        &mut transaction,
        &entities_to_sync,
        &KeySyncExtra::default(),
        KeySyncMode::Reidentify,
    )
    .await?;
    transaction.commit().await?;
    Ok(true)
}
