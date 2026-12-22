//! Canonical entity identity resolution, presentation grouping, and hierarchy merging.
//!
//! # Global Lock Hierarchy
//! Every write transaction touching `media_versions`, `media_presentations`,
//! and `media_entities` MUST obey this strict total order to prevent AB-BA
//! deadlocks:
//! 1. Transaction-scoped advisory locks (BEFORE any row locks):
//!    - `source-group:{library_id}:{item_type}:{source_group}`
//!    - `presentation:{presentation_id}` (ascending UUID order if multiple)
//!    - `{library_id}:{item_type}:{provider}:{external_id}` (ascending order)
//! 2. Row locks strictly bottom-up, ascending by `id`:
//!    - `media_versions` (`ORDER BY id FOR UPDATE`)
//!    - `media_presentations` (`ORDER BY id FOR UPDATE`)
//!    - `media_entities` (`ORDER BY id FOR UPDATE`)

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::HashSet;
use uuid::Uuid;

pub(super) async fn lock_source_group(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: Uuid,
    item_type: &str,
    source_group: &str,
) -> AppResult<()> {
    let lock_key = format!("source-group:{library_id}:{item_type}:{source_group}");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(super) async fn lock_presentation(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_id: Uuid,
) -> AppResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("presentation:{presentation_id}"))
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(super) async fn lock_provider_identities(
    transaction: &mut Transaction<'_, Postgres>,
    library_id: Uuid,
    item_type: &str,
    identities: &[(String, String)],
) -> AppResult<()> {
    let mut lock_identities = identities.to_vec();
    lock_identities.sort();
    lock_identities.dedup();
    for (provider, external_id) in &lock_identities {
        let lock_key = format!("{library_id}:{item_type}:{provider}:{external_id}");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(lock_key)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

/// Acquires `source-group` (if present) and `presentation` advisory locks for
/// `version_id` BEFORE any row locks, retrying if a concurrent split moves
/// `version_id` into a new presentation while waiting.
pub(super) async fn lock_version_scope_advisory(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: Uuid,
) -> AppResult<(Uuid, Uuid, String, bool)> {
    let mut locked_source_group: Option<String> = None;
    let mut locked_presentation: Option<Uuid> = None;

    for _ in 0..4 {
        let (presentation_id, library_id, item_type, source_group, is_synthetic): (
            Uuid,
            Uuid,
            String,
            Option<String>,
            bool,
        ) = sqlx::query_as(
            r#"SELECT version.presentation_id,
                      version.library_id,
                      entity.type,
                      presentation.source_group,
                      version.is_synthetic
                 FROM media_versions version
                 JOIN media_presentations presentation ON presentation.id = version.presentation_id
                 JOIN media_entities entity ON entity.id = version.entity_id
                WHERE version.id = $1"#,
        )
        .bind(version_id)
        .fetch_one(&mut **transaction)
        .await?;

        let normalized_group = source_group
            .as_deref()
            .map(str::trim)
            .filter(|group| !group.is_empty())
            .map(str::to_owned);

        if locked_presentation == Some(presentation_id) && locked_source_group == normalized_group {
            return Ok((presentation_id, library_id, item_type, is_synthetic));
        }

        if let Some(group) = normalized_group.as_deref()
            && locked_source_group.as_deref() != Some(group)
        {
            lock_source_group(transaction, library_id, &item_type, group).await?;
            locked_source_group = Some(group.to_owned());
        }
        if locked_presentation != Some(presentation_id) {
            lock_presentation(transaction, presentation_id).await?;
            locked_presentation = Some(presentation_id);
        }
    }

    Err(AppError::InternalError(
        "Media version presentation changed repeatedly while acquiring locks".into(),
    ))
}

pub(super) async fn lock_presentation_versions(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_id: Uuid,
) -> AppResult<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM media_versions WHERE presentation_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(presentation_id)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(ids)
}

pub(super) async fn lock_presentations_ordered(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_ids: &[Uuid],
) -> AppResult<Vec<Uuid>> {
    let mut ids = presentation_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM media_presentations WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(locked)
}

pub(super) async fn lock_entities_ordered(
    transaction: &mut Transaction<'_, Postgres>,
    entity_ids: &[Uuid],
) -> AppResult<Vec<Uuid>> {
    let mut ids = entity_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM media_entities WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    Ok(locked)
}

/// Clone only the local hierarchy shell when a presentation resolves to a
/// conflicting trusted identity. Scraped fields and provider mappings remain
/// canonical and are filled by the incoming metadata update.
pub(super) async fn create_provisional_entity(
    transaction: &mut Transaction<'_, Postgres>,
    source_entity_id: Uuid,
) -> AppResult<Uuid> {
    sqlx::query_scalar(
        r#"INSERT INTO media_entities (
               name, sort_name, type, parent_id, series_id, season_id,
               index_number, parent_index_number, date_created, date_modified,
               is_folder, library_id, search_text, pinyin_sort_name
           )
           SELECT name, sort_name, type, parent_id, series_id, season_id,
                  index_number, parent_index_number, NOW(), NOW(),
                  is_folder, library_id, search_text, pinyin_sort_name
             FROM media_entities
            WHERE id = $1
           RETURNING id"#,
    )
    .bind(source_entity_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(AppError::DatabaseError)
}

pub(super) async fn delete_entity_if_unused(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: Uuid,
) -> AppResult<()> {
    let removed = sqlx::query_scalar::<_, Uuid>(
        r#"DELETE FROM media_entities entity
           WHERE entity.id = $1
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
             )
           RETURNING entity.id"#,
    )
    .bind(entity_id)
    .fetch_optional(&mut **transaction)
    .await?;
    if removed.is_some() {
        sqlx::query("DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = $1")
            .bind(entity_id)
            .execute(&mut **transaction)
            .await?;
    }
    Ok(())
}

pub(super) async fn move_presentation_to_entity(
    transaction: &mut Transaction<'_, Postgres>,
    presentation_id: Uuid,
    current_entity_id: Uuid,
    target_entity_id: Uuid,
) -> AppResult<()> {
    if current_entity_id == target_entity_id {
        return Ok(());
    }

    // The composite presentation/version foreign key is deferred so this
    // group move is checked atomically at commit rather than half-applied.
    sqlx::query(
        "UPDATE media_presentations SET entity_id = $2, date_modified = NOW() WHERE id = $1 AND entity_id = $3",
    )
    .bind(presentation_id)
    .bind(target_entity_id)
    .bind(current_entity_id)
    .execute(&mut **transaction)
    .await?;
    let moved = sqlx::query(
        "UPDATE media_versions SET entity_id = $2, date_modified = NOW() WHERE presentation_id = $1 AND entity_id = $3",
    )
    .bind(presentation_id)
    .bind(target_entity_id)
    .bind(current_entity_id)
    .execute(&mut **transaction)
    .await?;
    if moved.rows_affected() == 0 {
        return Err(AppError::InternalError(
            "Presentation changed while updating canonical metadata".into(),
        ));
    }
    delete_entity_if_unused(transaction, current_entity_id).await
}

pub(super) async fn split_version_into_singleton_presentation(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: Uuid,
    source_presentation_id: Uuid,
    source_entity_id: Uuid,
) -> AppResult<(Uuid, Uuid)> {
    let entity_id = create_provisional_entity(transaction, source_entity_id).await?;
    let presentation_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO media_presentations (entity_id, library_id, source_group)
           SELECT $2, library_id, NULL
             FROM media_presentations
            WHERE id = $1
           RETURNING id"#,
    )
    .bind(source_presentation_id)
    .bind(entity_id)
    .fetch_one(&mut **transaction)
    .await?;
    let moved = sqlx::query(
        r#"UPDATE media_versions
              SET entity_id = $2,
                  presentation_id = $3,
                  source_group = NULL,
                  date_modified = NOW()
            WHERE id = $1
              AND presentation_id = $4
              AND entity_id = $5"#,
    )
    .bind(version_id)
    .bind(entity_id)
    .bind(presentation_id)
    .bind(source_presentation_id)
    .bind(source_entity_id)
    .execute(&mut **transaction)
    .await?;
    if moved.rows_affected() != 1 {
        return Err(AppError::InternalError(
            "Media version changed while splitting a source package".into(),
        ));
    }
    Ok((presentation_id, entity_id))
}

/// Resolve a scraped identity without changing the local presentation boundary.
/// Matching metadata is shared by moving only the current presentation's
/// versions to the canonical entity; other directory groups remain intact.
pub(super) async fn canonical_entity_for_version(
    transaction: &mut Transaction<'_, Postgres>,
    version_id: Uuid,
    provider_ids: Option<&JsonValue>,
    replace_provider_ids: bool,
) -> AppResult<CanonicalVersion> {
    let identities = provider_ids.map(trusted_provider_ids).unwrap_or_default();
    if identities.is_empty() && !replace_provider_ids {
        // Obey bottom-up lock order (`media_versions` -> `media_entities`) so
        // manual edits updating `run_time_ticks` never deadlock against
        // concurrent scanner deletes.
        let entity_id =
            sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1 FOR UPDATE")
                .bind(version_id)
                .fetch_one(&mut **transaction)
                .await
                .map_err(AppError::DatabaseError)?;
        return Ok(CanonicalVersion {
            entity_id,
            version_id,
            provider_ids: provider_ids.cloned(),
        });
    }

    // Tier 1: acquire ALL advisory locks (source-group -> presentation ->
    // sorted provider IDs) BEFORE taking any row locks.
    let (mut presentation_id, library_id, item_type, is_synthetic) =
        lock_version_scope_advisory(transaction, version_id).await?;
    lock_provider_identities(transaction, library_id, &item_type, &identities).await?;

    // Resolve current entity and any matching target synthetic version under
    // Tier 1 advisory locks BEFORE taking any Tier 2a row locks so all
    // participating `media_versions` rows can be locked together in ascending
    // UUID order.
    let mut current_entity_id: Uuid =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(version_id)
            .fetch_one(&mut **transaction)
            .await?;

    let mut matching_entity_id = None;
    for (identity_index, (provider, external_id)) in identities.iter().enumerate() {
        let candidate = sqlx::query_scalar::<_, Uuid>(
            r#"SELECT entity_id
                 FROM media_entity_provider_ids
                WHERE library_id = $1
                  AND media_type = $2
                  AND provider = $3
                  AND external_id = $4"#,
        )
        .bind(library_id)
        .bind(&item_type)
        .bind(provider)
        .bind(external_id)
        .fetch_optional(&mut **transaction)
        .await?;
        if let Some(candidate) = candidate {
            // A lower-priority match is usable only when it does not
            // contradict an incoming higher-priority provider. This allows a
            // TVDB-only entity to learn its TMDB ID while preventing a shared
            // IMDb series ID from collapsing unrelated episodes.
            let mut compatible = true;
            for (stronger_provider, stronger_external_id) in
                identities.iter().take(identity_index + 1)
            {
                let conflict = sqlx::query_scalar::<_, bool>(
                    r#"SELECT EXISTS (
                           SELECT 1
                             FROM media_entity_provider_ids
                            WHERE entity_id = $1
                              AND provider = $2
                              AND external_id <> $3
                       )"#,
                )
                .bind(candidate)
                .bind(stronger_provider)
                .bind(stronger_external_id)
                .fetch_one(&mut **transaction)
                .await?;
                if conflict {
                    compatible = false;
                    break;
                }
            }
            if compatible {
                matching_entity_id = Some(candidate);
                break;
            }
        }
    }

    let target_synthetic_version_id = if is_synthetic
        && matches!(item_type.as_str(), "Series" | "Season")
        && let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        Some(
            sqlx::query_scalar::<_, Uuid>(
                r#"SELECT id
                     FROM media_versions
                    WHERE entity_id = $1
                      AND is_synthetic = TRUE
                    ORDER BY public_id ASC
                    LIMIT 1"#,
            )
            .bind(target_entity_id)
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or_else(|| {
                AppError::InternalError(
                    "Synthetic hierarchy metadata resolved to an entity without a synthetic version"
                        .into(),
                )
            })?,
        )
    } else {
        None
    };

    // Tier 2a: lock all sibling versions in this presentation together with
    // `target_synthetic_version_id` (when merging duplicate synthetic
    // Series/Seasons) in a single ascending `id` order query.
    let mut version_ids_to_lock: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM media_versions WHERE presentation_id = $1")
            .bind(presentation_id)
            .fetch_all(&mut **transaction)
            .await?;
    if let Some(target_id) = target_synthetic_version_id {
        version_ids_to_lock.push(target_id);
    }
    version_ids_to_lock.sort_unstable();
    version_ids_to_lock.dedup();
    let locked_versions: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, presentation_id FROM media_versions WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&version_ids_to_lock)
    .fetch_all(&mut **transaction)
    .await?;
    if let Some(target_id) = target_synthetic_version_id
        && !locked_versions.iter().any(|(id, _)| *id == target_id)
    {
        return Err(AppError::InternalError(
            "Synthetic hierarchy metadata target version disappeared while locking".into(),
        ));
    }
    let presentation_versions: Vec<Uuid> = locked_versions
        .iter()
        .filter(|(_, pid)| *pid == presentation_id)
        .map(|(id, _)| *id)
        .collect();
    current_entity_id = sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
        .bind(version_id)
        .fetch_one(&mut **transaction)
        .await?;

    // Tier 2b -> 2c: lock presentation, then all participating entities
    // (including any child entities that will be repointed on synthetic
    // hierarchy merge) in ascending UUID order before mutating anything.
    lock_presentations_ordered(transaction, &[presentation_id]).await?;
    let mut entities_to_lock = vec![current_entity_id];
    if let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        entities_to_lock.push(target_entity_id);
        if is_synthetic && matches!(item_type.as_str(), "Series" | "Season") {
            let child_entities: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM media_entities WHERE parent_id = $1 OR series_id = $1 OR season_id = $1",
            )
            .bind(version_id)
            .fetch_all(&mut **transaction)
            .await?;
            entities_to_lock.extend(child_entities);
        }
    }
    lock_entities_ordered(transaction, &entities_to_lock).await?;

    let mut strongest_current_match = None;
    let mut strongest_current_conflict = None;
    for (identity_index, (provider, external_id)) in identities.iter().enumerate() {
        let (matches, conflicts): (bool, bool) = sqlx::query_as(
            r#"SELECT
                   EXISTS (
                       SELECT 1 FROM media_entity_provider_ids
                        WHERE entity_id = $1
                          AND provider = $2
                          AND external_id = $3
                   ),
                   EXISTS (
                       SELECT 1 FROM media_entity_provider_ids
                        WHERE entity_id = $1
                          AND provider = $2
                          AND external_id <> $3
                   )"#,
        )
        .bind(current_entity_id)
        .bind(provider)
        .bind(external_id)
        .fetch_one(&mut **transaction)
        .await?;
        if matches && strongest_current_match.is_none() {
            strongest_current_match = Some(identity_index);
        }
        if conflicts && strongest_current_conflict.is_none() {
            strongest_current_conflict = Some(identity_index);
        }
    }

    let must_detach_conflicting_identity = strongest_current_conflict
        .is_some_and(|conflict| strongest_current_match.is_none_or(|matching| conflict < matching));
    if must_detach_conflicting_identity {
        if presentation_versions.len() > 1 {
            // A contradictory identity inside one scanner package denotes a
            // separate work. Detach just that physical file into a singleton
            // presentation before attaching its own metadata entity.
            (presentation_id, current_entity_id) = split_version_into_singleton_presentation(
                transaction,
                version_id,
                presentation_id,
                current_entity_id,
            )
            .await?;
        } else {
            let shared_elsewhere = sqlx::query_scalar::<_, bool>(
                r#"SELECT EXISTS (
                       SELECT 1
                         FROM media_versions other
                        WHERE other.entity_id = $1
                          AND other.presentation_id <> $2
                   )"#,
            )
            .bind(current_entity_id)
            .bind(presentation_id)
            .fetch_one(&mut **transaction)
            .await?;
            if shared_elsewhere {
                // This presentation currently shares metadata with other
                // directories. Detach the whole group without touching them.
                let provisional_entity_id =
                    create_provisional_entity(transaction, current_entity_id).await?;
                move_presentation_to_entity(
                    transaction,
                    presentation_id,
                    current_entity_id,
                    provisional_entity_id,
                )
                .await?;
                current_entity_id = provisional_entity_id;
            } else {
                // Unshared singleton item: clear the conflicting provider
                // bindings in-place so existing `images` rows, artwork tags,
                // and unedited metadata are preserved intact.
                sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
                    .bind(current_entity_id)
                    .execute(&mut **transaction)
                    .await?;
                sqlx::query(
                    "UPDATE media_entities SET provider_ids = '{}'::jsonb, tmdb_collection_id = NULL, tmdb_collection_name = NULL, date_modified = NOW() WHERE id = $1",
                )
                .bind(current_entity_id)
                .execute(&mut **transaction)
                .await?;
            }
        }
    }

    let mut canonical_version_id = version_id;
    if let Some(target_entity_id) = matching_entity_id
        && target_entity_id != current_entity_id
    {
        if is_synthetic {
            if matches!(item_type.as_str(), "Series" | "Season") {
                let target_version_id = target_synthetic_version_id.ok_or_else(|| {
                    AppError::InternalError(
                        "Synthetic hierarchy metadata target version was not locked".into(),
                    )
                })?;
                merge_synthetic_hierarchy_references(transaction, version_id, target_version_id)
                    .await?;
                remove_redundant_synthetic_hierarchy_version(
                    transaction,
                    version_id,
                    presentation_id,
                    current_entity_id,
                    target_version_id,
                )
                .await?;
                canonical_version_id = target_version_id;
            } else {
                let target_synthetic = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM media_versions WHERE entity_id = $1 AND is_synthetic = TRUE)",
                )
                .bind(target_entity_id)
                .fetch_one(&mut **transaction)
                .await?;
                if target_synthetic {
                    return Err(AppError::InternalError(
                        "Cannot merge two synthetic hierarchy entities with the same provider identity"
                        .into(),
                    ));
                }
                move_presentation_to_entity(
                    transaction,
                    presentation_id,
                    current_entity_id,
                    target_entity_id,
                )
                .await?;
            }
        } else {
            move_presentation_to_entity(
                transaction,
                presentation_id,
                current_entity_id,
                target_entity_id,
            )
            .await?;
        }
        current_entity_id = target_entity_id;
    }

    // Resolve the target under the existing identity locks first. Rebuild its
    // bindings in the same transaction as the JSON replacement, including {}.
    if replace_provider_ids {
        sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
            .bind(current_entity_id)
            .execute(&mut **transaction)
            .await?;
    }
    let mut rejected_providers = HashSet::new();
    for (provider, external_id) in identities {
        let target_conflict = sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (
                   SELECT 1
                     FROM media_entity_provider_ids
                    WHERE entity_id = $1
                      AND provider = $2
                      AND external_id <> $3
               )"#,
        )
        .bind(current_entity_id)
        .bind(&provider)
        .bind(&external_id)
        .fetch_one(&mut **transaction)
        .await?;
        if target_conflict {
            rejected_providers.insert(provider);
            continue;
        }
        let identity_owner = sqlx::query_scalar::<_, Uuid>(
            r#"SELECT entity_id
                 FROM media_entity_provider_ids
                WHERE library_id = $1
                  AND media_type = $2
                  AND provider = $3
                  AND external_id = $4"#,
        )
        .bind(library_id)
        .bind(&item_type)
        .bind(&provider)
        .bind(&external_id)
        .fetch_optional(&mut **transaction)
        .await?;
        if identity_owner.is_some_and(|owner| owner != current_entity_id) {
            // Do not expose an identifier on this entity when its normalized
            // owner is a different canonical work.
            rejected_providers.insert(provider);
            continue;
        }
        sqlx::query(
            r#"INSERT INTO media_entity_provider_ids
                   (entity_id, library_id, media_type, provider, external_id)
               VALUES ($1, $2, $3, $4, $5)
               ON CONFLICT DO NOTHING"#,
        )
        .bind(current_entity_id)
        .bind(library_id)
        .bind(&item_type)
        .bind(provider)
        .bind(external_id)
        .execute(&mut **transaction)
        .await?;
    }
    let mut canonical_provider_ids = provider_ids.cloned();
    if let Some(provider_ids) = canonical_provider_ids
        .as_mut()
        .and_then(JsonValue::as_object_mut)
    {
        provider_ids
            .retain(|provider, _| !rejected_providers.contains(&provider.to_ascii_lowercase()));
    }
    Ok(CanonicalVersion {
        entity_id: current_entity_id,
        version_id: canonical_version_id,
        provider_ids: canonical_provider_ids,
    })
}

pub(super) struct CanonicalVersion {
    pub(super) entity_id: Uuid,
    pub(super) version_id: Uuid,
    pub(super) provider_ids: Option<JsonValue>,
}

/// Return the one client-visible synthetic version for a canonical TV
/// hierarchy entity. Metadata persistence uses this after identity resolution
/// so remote episode catalogues and child propagation do not follow an alias.
pub async fn canonical_hierarchy_version_id(
    pool: &PgPool,
    version_id: Uuid,
) -> AppResult<Option<Uuid>> {
    sqlx::query_scalar(
        r#"SELECT canonical.id
             FROM media_versions source
             JOIN media_entities entity ON entity.id = source.entity_id
             JOIN media_versions canonical
               ON canonical.entity_id = source.entity_id
              AND canonical.is_synthetic = TRUE
            WHERE source.id = $1
              AND source.is_synthetic = TRUE
              AND entity.type IN ('Series', 'Season')
            ORDER BY canonical.public_id ASC
            LIMIT 1"#,
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .map_err(AppError::DatabaseError)
}

/// When two synthetic series or season entities resolve to one provider
/// identity, retain one addressable hierarchy version and repoint all
/// descendants before moving the duplicate presentation to that entity.
async fn merge_synthetic_hierarchy_references(
    transaction: &mut Transaction<'_, Postgres>,
    source_version_id: Uuid,
    target_version_id: Uuid,
) -> AppResult<()> {
    for column in ["parent_id", "series_id", "season_id"] {
        sqlx::query(trusted_sql!(
            "UPDATE media_entities SET {column} = $2 WHERE {column} = $1"
        ))
        .bind(source_version_id)
        .bind(target_version_id)
        .execute(&mut **transaction)
        .await?;
    }

    sqlx::query(
        r#"INSERT INTO remote_episode_catalog (
               series_id, provider, season_number, episode_number, name,
               overview, premiere_date, production_year, updated_at
           )
           SELECT $2, provider, season_number, episode_number, name,
                  overview, premiere_date, production_year, updated_at
             FROM remote_episode_catalog
            WHERE series_id = $1
           ON CONFLICT (series_id, season_number, episode_number)
           DO UPDATE SET
               provider = EXCLUDED.provider,
               name = EXCLUDED.name,
               overview = EXCLUDED.overview,
               premiere_date = EXCLUDED.premiere_date,
               production_year = EXCLUDED.production_year,
               updated_at = EXCLUDED.updated_at"#,
    )
    .bind(source_version_id)
    .bind(target_version_id)
    .execute(&mut **transaction)
    .await?;
    sqlx::query("DELETE FROM remote_episode_catalog WHERE series_id = $1")
        .bind(source_version_id)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Move references before deleting the old versions. Multiple sources can
/// share a survivor, so rank progress including the survivor itself and
/// aggregate flags independently. The old rows cascade on version deletion.
pub(super) async fn migrate_version_references(
    tx: &mut Transaction<'_, Postgres>,
    old_ids: &[Uuid],
    new_ids: &[Uuid],
) -> AppResult<()> {
    if old_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"WITH mapping AS (
               SELECT * FROM UNNEST($1::uuid[], $2::uuid[]) AS m(old_id, new_id)
               UNION SELECT id, id FROM UNNEST($2::uuid[]) AS target(id)
           ), locked AS (
               SELECT u.*, m.new_id FROM user_item_data u
               JOIN mapping m ON m.old_id = u.item_id
               ORDER BY u.user_id, u.item_id FOR UPDATE OF u
           )
           INSERT INTO user_item_data (
               user_id, item_id, playback_position_ticks, play_count, is_favorite,
               played, last_played_date, rating, hide_from_resume, playback_position_updated_at
           )
           SELECT DISTINCT ON (user_id, new_id)
                  user_id, new_id, playback_position_ticks, MAX(play_count) OVER siblings,
                  BOOL_OR(is_favorite) OVER siblings, BOOL_OR(played) OVER siblings,
                  last_played_date, COALESCE(rating, MAX(rating) OVER siblings),
                  hide_from_resume, playback_position_updated_at
           FROM locked
           WINDOW siblings AS (PARTITION BY user_id, new_id)
           ORDER BY user_id, new_id, last_played_date DESC NULLS LAST,
                    playback_position_updated_at DESC NULLS LAST, (item_id = new_id) DESC, item_id
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               playback_position_ticks = EXCLUDED.playback_position_ticks,
               play_count = EXCLUDED.play_count,
               is_favorite = EXCLUDED.is_favorite,
               played = EXCLUDED.played,
               last_played_date = EXCLUDED.last_played_date,
               rating = EXCLUDED.rating,
               hide_from_resume = EXCLUDED.hide_from_resume,
               playback_position_updated_at = EXCLUDED.playback_position_updated_at"#,
    )
    .bind(old_ids)
    .bind(new_ids)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        r#"INSERT INTO collection_items (collection_id, item_id, sort_order, added_at)
           SELECT DISTINCT ON (c.collection_id, m.new_id)
                  c.collection_id, m.new_id, c.sort_order, c.added_at
             FROM collection_items c
             JOIN UNNEST($1::uuid[], $2::uuid[]) AS m(old_id, new_id) ON c.item_id = m.old_id
            ORDER BY c.collection_id, m.new_id, c.sort_order, c.added_at
           ON CONFLICT (collection_id, item_id) DO UPDATE SET
               sort_order = EXCLUDED.sort_order, added_at = EXCLUDED.added_at
           WHERE (EXCLUDED.sort_order, EXCLUDED.added_at)
               < (collection_items.sort_order, collection_items.added_at)"#,
    )
    .bind(old_ids)
    .bind(new_ids)
    .execute(&mut **tx)
    .await?;

    for (table, column) in [
        ("playlist_items", "item_id"),
        ("sessions", "now_playing_item_id"),
        ("activity_log", "item_id"),
    ] {
        sqlx::query(trusted_sql!(
            "UPDATE {table} t SET {column} = m.new_id
             FROM UNNEST($1::uuid[], $2::uuid[]) AS m(old_id, new_id)
             WHERE t.{column} = m.old_id"
        ))
        .bind(old_ids)
        .bind(new_ids)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Remove the duplicate, non-playable hierarchy node after its children have
/// been repointed. Synthetic containers are singleton presentations, so
/// retaining both versions would expose the same Series/Season twice.
async fn remove_redundant_synthetic_hierarchy_version(
    transaction: &mut Transaction<'_, Postgres>,
    source_version_id: Uuid,
    source_presentation_id: Uuid,
    source_entity_id: Uuid,
    target_version_id: Uuid,
) -> AppResult<()> {
    let (presentation_versions, entity_versions): (i64, i64) = sqlx::query_as(
        r#"SELECT
               (SELECT COUNT(*) FROM media_versions WHERE presentation_id = $1),
               (SELECT COUNT(*) FROM media_versions WHERE entity_id = $2)"#,
    )
    .bind(source_presentation_id)
    .bind(source_entity_id)
    .fetch_one(&mut **transaction)
    .await?;
    if presentation_versions != 1 || entity_versions != 1 {
        return Err(AppError::InternalError(
            "Refusing to remove a non-singleton synthetic hierarchy presentation".into(),
        ));
    }

    migrate_version_references(transaction, &[source_version_id], &[target_version_id]).await?;

    sqlx::query("DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = $1")
        .bind(source_entity_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_versions WHERE id = $1")
        .bind(source_version_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_presentations WHERE id = $1")
        .bind(source_presentation_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("DELETE FROM media_entities WHERE id = $1")
        .bind(source_entity_id)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(super) fn trusted_provider_ids(provider_ids: &JsonValue) -> Vec<(String, String)> {
    let Some(ids) = provider_ids.as_object() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut identities = Vec::new();
    for provider in ["Tmdb", "Tvdb", "Imdb"] {
        if let Some(value) = ids.iter().find_map(|(key, value)| {
            key.eq_ignore_ascii_case(provider)
                .then(|| value.as_str())
                .flatten()
        }) {
            let value = value.trim();
            if !value.is_empty() {
                let provider = provider.to_ascii_lowercase();
                let external_id = value.to_ascii_lowercase();
                if seen.insert((provider.clone(), external_id.clone())) {
                    identities.push((provider, external_id));
                }
            }
        }
    }
    identities
}

pub enum MergeVersionsResult {
    Merged(Vec<String>),
    MissingItem(Uuid),
    Incompatible,
}

/// Manually merge selected playable versions into a primary version's
/// canonical entity and presentation group inside one transaction.
///
/// Obeys the global bottom-up lock order (`media_versions` ->
/// `media_presentations` -> `media_entities`, ascending by `id`) and validates
/// live ownership after locking so concurrent metadata updates or deletes
/// cannot cause TOCTOU corruption or AB-BA deadlocks.
pub async fn merge_versions_into_primary(
    pool: &PgPool,
    primary_version_id: Uuid,
    secondary_version_ids: &[Uuid],
) -> AppResult<MergeVersionsResult> {
    let mut requested_ids = Vec::with_capacity(secondary_version_ids.len() + 1);
    requested_ids.push(primary_version_id);
    for &id in secondary_version_ids {
        if id != primary_version_id && !requested_ids.contains(&id) {
            requested_ids.push(id);
        }
    }
    if requested_ids.len() < 2 {
        return Ok(MergeVersionsResult::Merged(Vec::new()));
    }

    let mut tx = pool.begin().await?;

    // Tier 2a: lock all participating media_versions in ascending id order.
    let locked_versions: Vec<(Uuid, Uuid, Uuid, Uuid, String, bool)> = sqlx::query_as(
        r#"SELECT version.id,
                  version.entity_id,
                  version.presentation_id,
                  version.library_id,
                  entity.type,
                  entity.is_folder
             FROM media_versions version
             JOIN media_entities entity ON entity.id = version.entity_id
            WHERE version.id = ANY($1)
            ORDER BY version.id
            FOR UPDATE OF version"#,
    )
    .bind(&requested_ids)
    .fetch_all(&mut *tx)
    .await?;

    let mut by_id = std::collections::HashMap::with_capacity(locked_versions.len());
    for row in locked_versions {
        by_id.insert(row.0, row);
    }
    for &id in &requested_ids {
        if !by_id.contains_key(&id) {
            tx.rollback().await?;
            return Ok(MergeVersionsResult::MissingItem(id));
        }
    }

    let primary = by_id[&primary_version_id].clone();
    let (_, primary_entity_id, primary_presentation_id, primary_library_id, ref primary_type, _) =
        primary;
    if by_id
        .values()
        .any(|row| row.3 != primary_library_id || row.4 != *primary_type || row.5)
    {
        tx.rollback().await?;
        return Ok(MergeVersionsResult::Incompatible);
    }

    let all_presentation_ids: Vec<Uuid> = by_id.values().map(|row| row.2).collect();
    let all_entity_ids: Vec<Uuid> = by_id.values().map(|row| row.1).collect();

    // Tier 2b -> 2c: lock presentations then entities in ascending id order.
    lock_presentations_ordered(&mut tx, &all_presentation_ids).await?;
    lock_entities_ordered(&mut tx, &all_entity_ids).await?;

    // Multiple versions sharing one presentation must have a non-null
    // `source_group` to satisfy `media_versions_singleton_presentation_unique`
    // (`UNIQUE (presentation_id) WHERE source_group IS NULL`). Reuse the
    // primary presentation's group if it already has one, otherwise assign a
    // deterministic manual group key.
    let existing_group: Option<String> =
        sqlx::query_scalar("SELECT source_group FROM media_presentations WHERE id = $1")
            .bind(primary_presentation_id)
            .fetch_one(&mut *tx)
            .await?;
    let merged_source_group = existing_group
        .filter(|group| !group.trim().is_empty())
        .unwrap_or_else(|| format!("manual:{primary_presentation_id}"));

    sqlx::query(
        "UPDATE media_presentations SET source_group = $2, date_modified = NOW() WHERE id = $1 AND source_group IS NULL",
    )
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE media_versions SET source_group = $2, date_modified = NOW() WHERE presentation_id = $1 AND source_group IS NULL",
    )
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;

    let secondary_ids: Vec<Uuid> = requested_ids
        .iter()
        .copied()
        .filter(|id| *id != primary_version_id)
        .collect();
    let secondary_presentation_ids: Vec<Uuid> = secondary_ids
        .iter()
        .map(|id| by_id[id].2)
        .filter(|presentation_id| *presentation_id != primary_presentation_id)
        .collect();
    let secondary_entity_ids: Vec<Uuid> = secondary_ids
        .iter()
        .map(|id| by_id[id].1)
        .filter(|entity_id| *entity_id != primary_entity_id)
        .collect();

    sqlx::query(
        "UPDATE media_versions SET entity_id = $2, presentation_id = $3, source_group = $4, date_modified = NOW() WHERE id = ANY($1)",
    )
    .bind(&secondary_ids)
    .bind(primary_entity_id)
    .bind(primary_presentation_id)
    .bind(&merged_source_group)
    .execute(&mut *tx)
    .await?;
    if !secondary_presentation_ids.is_empty() {
        sqlx::query(
            r#"DELETE FROM media_presentations presentation
               WHERE presentation.id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_versions version
                     WHERE version.presentation_id = presentation.id
                 )"#,
        )
        .bind(&secondary_presentation_ids)
        .execute(&mut *tx)
        .await?;
    }
    let removed_image_paths: Vec<String> = if !secondary_entity_ids.is_empty() {
        sqlx::query(
            r#"DELETE FROM media_entities entity
               WHERE entity.id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
                 )"#,
        )
        .bind(&secondary_entity_ids)
        .execute(&mut *tx)
        .await?;
        sqlx::query_scalar(
            r#"DELETE FROM images image
               WHERE image.owner_type = 'Entity'
                 AND image.owner_id = ANY($1)
                 AND NOT EXISTS (
                     SELECT 1 FROM media_entities entity WHERE entity.id = image.owner_id
                 )
               RETURNING image.path"#,
        )
        .bind(&secondary_entity_ids)
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    tx.commit().await?;
    Ok(MergeVersionsResult::Merged(removed_image_paths))
}
