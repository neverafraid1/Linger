//! Media entity/version insertion, metadata & media-info updates, and deletion.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::versions::{
    CanonicalResolution, CanonicalResolveOptions, CanonicalVersion, LockedReset, LockedVersion,
    begin_version_change, canonical_entity_for_version_with_options,
    clear_entity_provider_identity_tx, create_provisional_entity, lock_entities_ordered,
    lock_presentations_ordered, lock_provider_identities, lock_reset_source, lock_source_group,
    lock_version_families, lock_version_scope_advisory, lock_versions_ordered_mixed,
    migrate_version_references, move_presentation_to_entity, required_entity_id_for_version_tx,
    split_version_into_singleton_presentation, version_membership_locked,
};
use crate::repo::user_data_key::{
    self, EntityUserDataKeys, KeySyncExtra, KeySyncMode, merge_content_keys_in_tx,
    sync_locked_entities_user_data_keys,
};

fn parent_versions(row: &MediaItemInsert) -> Vec<i64> {
    [row.parent_id, row.series_id, row.season_id]
        .into_iter()
        .flatten()
        .collect()
}

fn series_version(row: &MediaItemInsert) -> Option<i64> {
    match row.item_type.as_str() {
        "Season" | "Episode" => row.series_id,
        _ => None,
    }
}

/// Call after locking all referenced parent versions. The series cannot move
/// between reading its entity ID and taking the entity lock.
async fn locked_series_providers(
    tx: &mut Transaction<'_, Postgres>,
    row: &MediaItemInsert,
) -> AppResult<Option<JsonValue>> {
    let Some(series_id) = series_version(row) else {
        return Ok(None);
    };
    Ok(sqlx::query_scalar(
        r#"SELECT entity.provider_ids
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1 FOR SHARE OF entity"#,
    )
    .bind(series_id)
    .fetch_optional(&mut **tx)
    .await?)
}

fn insert_keys(
    row: &MediaItemInsert,
    provider_ids: &JsonValue,
    series_providers: Option<&JsonValue>,
) -> EntityUserDataKeys {
    let mut keys = user_data_key::derive_entity_user_data_keys(
        0,
        &row.item_type,
        provider_ids,
        series_providers,
        row.parent_index_number,
        row.index_number,
    );
    // The BEFORE INSERT trigger fills in the real entity ID for fallback keys.
    if user_data_key::is_entity_fallback_key(&keys.canonical_key) {
        keys.canonical_key.clear();
    }
    keys
}

pub async fn insert(pool: &PgPool, row: &MediaItemInsert) -> AppResult<i64> {
    let (version_id, _, _) = insert_with_status(pool, row).await?;
    Ok(version_id)
}

/// Returns (version ID, entity ID, created new entity).
pub async fn insert_with_status(
    pool: &PgPool,
    row: &MediaItemInsert,
) -> AppResult<(i64, i64, bool)> {
    let (id, entity_id, created, _) = insert_or_replace(pool, None, row).await?;
    Ok((id, entity_id, created))
}

/// Free the old path and insert the replacement atomically. Only committed
/// deletions are exposed to the scanner for post-commit cache cleanup.
pub async fn replace_version_with_insert(
    pool: &PgPool,
    replace_id: i64,
    item: &MediaItemInsert,
) -> AppResult<(i64, i64, bool, DeletedMediaCleanup)> {
    insert_or_replace(pool, Some(replace_id), item).await
}

async fn insert_or_replace(
    pool: &PgPool,
    replace_id: Option<i64>,
    row: &MediaItemInsert,
) -> AppResult<(i64, i64, bool, DeletedMediaCleanup)> {
    let group = row
        .source_group
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let parents = parent_versions(row);
    let extracted = extract_insert_fields(row);
    // Keep the common, independent insert to one atomic statement.
    if replace_id.is_none() && group.is_none() && parents.is_empty() {
        let (id, entity_id) = insert_scanned_entity(pool, row, &extracted, None, None).await?;
        return Ok((id, entity_id, true, DeletedMediaCleanup::default()));
    }

    loop {
        let mut tx = pool.begin().await?;
        if let Some(group) = group {
            lock_source_group(&mut tx, row.library_id, &row.item_type, group).await?;
        }
        let deletion = if let Some(id) = replace_id {
            // Library deletion locks the parent before cascading into versions.
            // Take the replacement's FK lock in that same order.
            sqlx::query("SELECT 1 FROM libraries WHERE id = $1 FOR KEY SHARE")
                .bind(row.library_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Library {} not found", row.library_id))
                })?;
            lock_deletion_versions(&mut tx, &[id], None, &parents).await?
        } else {
            lock_versions_ordered_mixed(&mut tx, &[], &parents).await?;
            LockedDeletion::default()
        };

        if let Some(id) = replace_id
            && deletion.targets.is_empty()
        {
            return Err(AppError::NotFound(format!("Item {id} not found")));
        }

        // Lock the union of old and new presentations, then their entities.
        // The source group can disappear while waiting for a concurrent delete.
        let destination = insert_destination(&mut tx, row, group, replace_id).await?;
        let mut entities = Vec::new();
        if let Some((_, id)) = destination {
            entities.push(id);
        } else if replace_id.is_some()
            && let Some(series_id) = series_version(row)
        {
            entities.push(required_entity_id_for_version_tx(&mut tx, series_id).await?);
        }
        let presentations = destination.map(|(id, _)| id);
        if !deletion
            .lock_parents(&mut tx, presentations, entities)
            .await?
            || destination != insert_destination(&mut tx, row, group, replace_id).await?
        {
            tx.rollback().await?;
            continue;
        }

        let cleanup = deletion.execute(&mut tx).await?;
        let (id, entity_id, created) = match destination {
            Some((presentation_id, entity_id)) => {
                let id =
                    insert_sibling(&mut tx, row, &extracted, group, presentation_id, entity_id)
                        .await?;
                (id, entity_id, false)
            }
            None => {
                let series = locked_series_providers(&mut tx, row).await?;
                let (id, entity_id) =
                    insert_scanned_entity(&mut *tx, row, &extracted, group, series.as_ref())
                        .await?;
                (id, entity_id, true)
            }
        };
        tx.commit().await?;
        return Ok((id, entity_id, created, cleanup));
    }
}

async fn insert_scanned_entity<'e, E>(
    executor: E,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
    group: Option<&str>,
    series: Option<&JsonValue>,
) -> AppResult<(i64, i64)>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let key = user_data_key::derive_entity_user_data_key_for_insert(
        &row.item_type,
        &row.provider_ids,
        series,
        row.parent_index_number,
        row.index_number,
    );
    insert_new_entity(
        executor,
        row,
        extracted,
        &row.provider_ids,
        &key,
        InsertMode::Scan(group),
    )
    .await
}

async fn insert_destination(
    tx: &mut Transaction<'_, Postgres>,
    row: &MediaItemInsert,
    group: Option<&str>,
    replace_id: Option<i64>,
) -> AppResult<Option<(i64, i64)>> {
    let Some(group) = group else {
        return Ok(None);
    };
    // A singleton presentation removed by this replacement cannot be reused.
    Ok(sqlx::query_as(
        r#"SELECT p.id, p.entity_id FROM media_presentations p
           JOIN media_entities e ON e.id = p.entity_id
           WHERE p.library_id = $1 AND p.source_group = $2 AND e.type = $3
             AND ($4::bigint IS NULL OR EXISTS (
                 SELECT 1 FROM media_versions v
                 WHERE v.presentation_id = p.id AND v.id <> $4
             ))
           ORDER BY p.id LIMIT 1"#,
    )
    .bind(row.library_id)
    .bind(group)
    .bind(&row.item_type)
    .bind(replace_id)
    .fetch_optional(&mut **tx)
    .await?)
}

async fn insert_sibling(
    tx: &mut Transaction<'_, Postgres>,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
    source_group: Option<&str>,
    presentation_id: i64,
    entity_id: i64,
) -> AppResult<i64> {
    let version_id: i64 = sqlx::query_scalar(
        r#"INSERT INTO media_versions (
               entity_id, presentation_id, library_id, path, is_synthetic, date_created, date_modified,
               run_time_ticks, video_codec, audio_codec, width, height,
               average_frame_rate, container, size, media_sources, media_streams,
               chapters, extra_data, source_group, strm_target,
               intro_start_ticks, intro_end_ticks, credits_start_ticks
           ) VALUES (
               $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24
           ) RETURNING id"#,
    )
    .bind(entity_id)
    .bind(presentation_id)
    .bind(row.library_id)
    .bind(&row.path)
    .bind(row.is_synthetic)
    .bind(row.date_created)
    .bind(row.date_modified)
    .bind(row.run_time_ticks)
    .bind(&row.video_codec)
    .bind(&row.audio_codec)
    .bind(row.width)
    .bind(row.height)
    .bind(row.average_frame_rate)
    .bind(&row.container)
    .bind(row.size)
    .bind(&row.media_sources)
    .bind(&row.media_streams)
    .bind(&row.chapters)
    .bind(&extracted.version_extra_data)
    .bind(source_group)
    .bind(&extracted.strm_target)
    .bind(extracted.intro_start_ticks)
    .bind(extracted.intro_end_ticks)
    .bind(extracted.credits_start_ticks)
    .fetch_one(&mut **tx)
    .await?;
    Ok(version_id)
}

enum InsertMode<'a> {
    Scan(Option<&'a str>),
    Migration,
}

// Scans retain their original media sources. Imports rewrite the embedded
// source and item IDs using the newly allocated public version ID.
const INSERT_NEW_ENTITY_SQL: &str = r#"WITH next_ver AS MATERIALIZED (
               SELECT nextval('public.emby_public_media_id_seq') AS id
           ), entity AS (
               INSERT INTO media_entities (
                   name, original_title, sort_name, type, parent_id, series_id, season_id,
                   index_number, parent_index_number, production_year, community_rating,
                   official_rating, date_created, date_modified, premiere_date, end_date,
                   is_folder, library_id, overview, tagline, provider_ids,
                   image_tags, backdrop_image_tags, people, genres, studios, tags,
                   external_urls, remote_trailers, locked_fields, extra_data,
                   search_text, pinyin_sort_name,
                   is_locked, tmdb_collection_id, tmdb_collection_name, user_data_key
               ) VALUES (
                   $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,
                   $17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,
                   $46,$47,$48,$49,$50,$55
               ) RETURNING id
           ), presentation AS (
               INSERT INTO media_presentations (
                   entity_id, library_id, source_group, date_created, date_modified
               ) SELECT id, $18, $56, $13, $14 FROM entity
               RETURNING id
           ), version AS (
               INSERT INTO media_versions (
                   id, entity_id, presentation_id, library_id, path, is_synthetic, date_created,
                   date_modified, run_time_ticks, video_codec, audio_codec, width, height,
                   average_frame_rate, container, size, media_sources, media_streams, chapters,
                   extra_data, source_group, strm_target,
                   intro_start_ticks, intro_end_ticks, credits_start_ticks
               ) SELECT next_ver.id, entity.id, presentation.id, $18, $32, $33, $13, $14, $34, $35, $36,
                        $37, $38, $39, $40, $41,
                        CASE WHEN $57 THEN COALESCE(
                            (
                                SELECT jsonb_agg(
                                    CASE
                                        WHEN jsonb_typeof(src.value) = 'object' THEN
                                            jsonb_set(
                                                jsonb_set(
                                                    src.value,
                                                    '{Id}',
                                                    to_jsonb(
                                                        CASE WHEN src.ordinality = 1
                                                             THEN 'mediasource_' || next_ver.id::text
                                                             ELSE 'mediasource_' || next_ver.id::text || '_' || (src.ordinality - 1)::text
                                                        END
                                                    ),
                                                    true
                                                ),
                                                '{ItemId}',
                                                to_jsonb(next_ver.id::text),
                                                true
                                            )
                                        ELSE src.value
                                    END
                                    ORDER BY src.ordinality
                                )
                                FROM jsonb_array_elements(
                                    CASE WHEN jsonb_typeof($42::jsonb) = 'array' THEN $42::jsonb ELSE '[]'::jsonb END
                                ) WITH ORDINALITY AS src(value, ordinality)
                            ),
                            '[]'::jsonb
                        ) ELSE $42::jsonb END,
                        $43, $44, $45, $56, $51, $52, $53, $54
                 FROM next_ver CROSS JOIN entity CROSS JOIN presentation
               RETURNING id, entity_id
           ) SELECT id, entity_id FROM version"#;

async fn insert_new_entity<'e, E>(
    executor: E,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
    provider_ids: &JsonValue,
    user_data_key: &str,
    mode: InsertMode<'_>,
) -> AppResult<(i64, i64)>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let (search_text, pinyin_sort_name) = crate::repo::search_index::entity_search_and_sort_keys(
        &row.name,
        row.original_title.as_deref(),
        row.sort_name.as_deref(),
        &extracted.entity_extra_data,
    );
    let (group, rewrite_sources) = match mode {
        InsertMode::Scan(group) => (group, false),
        InsertMode::Migration => (None, true),
    };
    sqlx::query_as::<_, (i64, i64)>(INSERT_NEW_ENTITY_SQL)
        .bind(&row.name)
        .bind(&row.original_title)
        .bind(&row.sort_name)
        .bind(&row.item_type)
        .bind(row.parent_id)
        .bind(row.series_id)
        .bind(row.season_id)
        .bind(row.index_number)
        .bind(row.parent_index_number)
        .bind(row.production_year)
        .bind(normalized_community_rating(row.community_rating))
        .bind(&row.official_rating)
        .bind(row.date_created)
        .bind(row.date_modified)
        .bind(row.premiere_date)
        .bind(row.end_date)
        .bind(row.is_folder)
        .bind(row.library_id)
        .bind(&row.overview)
        .bind(&row.tagline)
        .bind(provider_ids)
        .bind(&row.image_tags)
        .bind(&row.backdrop_image_tags)
        .bind(&row.people)
        .bind(&row.genres)
        .bind(&row.studios)
        .bind(&row.tags)
        .bind(&row.external_urls)
        .bind(&row.remote_trailers)
        .bind(&row.locked_fields)
        .bind(&extracted.entity_extra_data)
        .bind(&row.path)
        .bind(row.is_synthetic)
        .bind(row.run_time_ticks)
        .bind(&row.video_codec)
        .bind(&row.audio_codec)
        .bind(row.width)
        .bind(row.height)
        .bind(row.average_frame_rate)
        .bind(&row.container)
        .bind(row.size)
        .bind(&row.media_sources)
        .bind(&row.media_streams)
        .bind(&row.chapters)
        .bind(&extracted.version_extra_data)
        .bind(&search_text)
        .bind(&pinyin_sort_name)
        .bind(extracted.is_locked)
        .bind(&extracted.tmdb_collection_id)
        .bind(&extracted.tmdb_collection_name)
        .bind(&extracted.strm_target)
        .bind(extracted.intro_start_ticks)
        .bind(extracted.intro_end_ticks)
        .bind(extracted.credits_start_ticks)
        .bind(user_data_key)
        .bind(group)
        .bind(rewrite_sources)
        .fetch_one(executor)
        .await
        .map_err(AppError::DatabaseError)
}

fn migration_scopes(row: &MediaItemInsert, keys: &EntityUserDataKeys) -> Vec<String> {
    if keys.alias_keys.is_empty() {
        return Vec::new();
    }
    let mut scopes =
        user_data_key::cross_library_scopes_for_provider_ids(&row.item_type, &row.provider_ids);
    scopes.extend(
        std::iter::once(&keys.canonical_key)
            .chain(&keys.alias_keys)
            .filter_map(|key| user_data_key::cross_library_key_lock_scope(key)),
    );
    scopes.sort();
    scopes.dedup();
    scopes
}

/// Any existing binding requires canonical resolution, including an identity
/// owned by another series. It must be filtered out before inserting bindings.
async fn migration_owner_exists(
    tx: &mut Transaction<'_, Postgres>,
    row: &MediaItemInsert,
    providers: &[&str],
    external_ids: &[&str],
) -> AppResult<bool> {
    if providers.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM UNNEST($3::text[], $4::text[]) AS q(provider, external_id)
                 JOIN media_entity_provider_ids p
                   ON p.library_id = $1
                  AND p.media_type = $2
                  AND p.provider = q.provider
                  AND p.external_id = q.external_id
           )"#,
    )
    .bind(row.library_id)
    .bind(&row.item_type)
    .bind(providers)
    .bind(external_ids)
    .fetch_one(&mut **tx)
    .await?)
}

/// Identifies the survivor of a migration write. Only a newly created version
/// belongs to the caller for the purpose of rolling back an empty hierarchy.
#[derive(Debug, Clone, Copy)]
pub struct MigrationWrite {
    pub version_id: i64,
    pub entity_id: i64,
    pub created: bool,
    pub preserved_locked_target: bool,
}

impl MigrationWrite {
    pub fn preserved(version_id: i64, entity_id: i64) -> Self {
        Self {
            version_id,
            entity_id,
            created: false,
            preserved_locked_target: true,
        }
    }

    fn created(version_id: i64, entity_id: i64) -> Self {
        Self {
            version_id,
            entity_id,
            created: true,
            preserved_locked_target: false,
        }
    }
}

pub async fn insert_migrated_item(pool: &PgPool, row: &MediaItemInsert) -> AppResult<(i64, i64)> {
    let result = row.insert_migrated_with_status(pool).await?;
    Ok((result.version_id, result.entity_id))
}

impl MediaItemInsert {
    pub async fn insert_migrated_with_status(&self, pool: &PgPool) -> AppResult<MigrationWrite> {
        let extracted = extract_insert_fields(self);
        let identities = user_data_key::trusted_provider_pairs_from_json(&self.provider_ids);
        let parents = parent_versions(self);
        if identities.is_empty() && parents.is_empty() {
            let keys = insert_keys(self, &self.provider_ids, None);
            let (version_id, entity_id) = insert_new_entity(
                pool,
                self,
                &extracted,
                &self.provider_ids,
                &keys.canonical_key,
                InsertMode::Migration,
            )
            .await?;
            return Ok(MigrationWrite::created(version_id, entity_id));
        }
        insert_migrated_with_locks(pool, self, &extracted, &identities, &parents).await
    }
}

/// Probe only to plan advisory locks. Both the key written to the entity and
/// every alias used for migration must come from the locked series snapshot.
async fn insert_migrated_with_locks(
    pool: &PgPool,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
    identities: &[(String, String)],
    parents: &[i64],
) -> AppResult<MigrationWrite> {
    let providers: Vec<_> = identities.iter().map(|(p, _)| p.as_str()).collect();
    let external_ids: Vec<_> = identities.iter().map(|(_, id)| id.as_str()).collect();
    let mut scopes: Option<Vec<String>> = None;
    for _ in 0..4 {
        let mut tx = pool.begin().await?;
        lock_provider_identities(&mut tx, row.library_id, &row.item_type, identities).await?;
        if migration_owner_exists(&mut tx, row, &providers, &external_ids).await? {
            tx.rollback().await?;
            return insert_migrated_sibling(pool, row, extracted).await;
        }
        let planned = if let Some(scopes) = scopes.take() {
            scopes
        } else {
            let probe = if let Some(series_id) = series_version(row) {
                sqlx::query_scalar::<_, JsonValue>(
                    r#"SELECT e.provider_ids FROM media_versions v
                       JOIN media_entities e ON e.id = v.entity_id WHERE v.id = $1"#,
                )
                .bind(series_id)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            migration_scopes(row, &insert_keys(row, &row.provider_ids, probe.as_ref()))
        };
        user_data_key::lock_udk_scopes_advisory(&mut tx, &planned).await?;
        lock_versions_ordered_mixed(&mut tx, &[], parents).await?;
        let series = locked_series_providers(&mut tx, row).await?;
        let keys = insert_keys(row, &row.provider_ids, series.as_ref());
        let required = migration_scopes(row, &keys);
        if required != planned {
            tx.rollback().await?;
            scopes = Some(required);
            continue;
        }

        let (version_id, entity_id) = insert_new_entity(
            &mut *tx,
            row,
            extracted,
            &row.provider_ids,
            &keys.canonical_key,
            InsertMode::Migration,
        )
        .await?;
        if !identities.is_empty() {
            sqlx::query(
                r#"INSERT INTO media_entity_provider_ids
                       (entity_id, library_id, media_type, provider, external_id)
                   SELECT $1, $2, $3, q.provider, q.external_id
                     FROM UNNEST($4::text[], $5::text[]) AS q(provider, external_id)"#,
            )
            .bind(entity_id)
            .bind(row.library_id)
            .bind(&row.item_type)
            .bind(&providers)
            .bind(&external_ids)
            .execute(&mut *tx)
            .await?;
        }
        if !keys.alias_keys.is_empty() {
            let targets = vec![keys.canonical_key; keys.alias_keys.len()];
            merge_content_keys_in_tx(&mut tx, &keys.alias_keys, &targets).await?;
        }
        tx.commit().await?;
        return Ok(MigrationWrite::created(version_id, entity_id));
    }

    Err(AppError::InternalError(
        "Series identity changed repeatedly while planning migrated item locks".into(),
    ))
}

/// A provider collision goes through the regular canonical merge path. The
/// provisional version has no trusted providers and does not migrate aliases.
async fn insert_migrated_sibling(
    pool: &PgPool,
    row: &MediaItemInsert,
    extracted: &ExtractedInsertFields,
) -> AppResult<MigrationWrite> {
    let mut tx = pool.begin().await?;
    lock_versions_ordered_mixed(&mut tx, &[], &parent_versions(row)).await?;
    let series = locked_series_providers(&mut tx, row).await?;
    let empty_providers = serde_json::json!({});
    let keys = insert_keys(row, &empty_providers, series.as_ref());
    let (version_id, _) = insert_new_entity(
        &mut *tx,
        row,
        extracted,
        &empty_providers,
        &keys.canonical_key,
        InsertMode::Migration,
    )
    .await?;
    tx.commit().await?;
    let merge_update = MediaItemUpdate {
        provider_ids: Some(row.provider_ids.clone()),
        index_number: row.index_number,
        parent_index_number: row.parent_index_number,
        ..Default::default()
    };
    let result = update_metadata_with_status(pool, version_id, &merge_update, false).await;
    match result {
        Ok(mut outcome) => {
            outcome.created = outcome.version_id == version_id;
            Ok(outcome)
        }
        Err(error) => {
            // The provisional version was committed before canonical locking.
            // Failed resolution must not strand an empty synthetic container.
            if row.is_synthetic
                && let Err(cleanup) = delete_orphaned_synthetic_tv_containers(
                    pool,
                    row.library_id,
                    &row.item_type,
                    Some(&[version_id]),
                )
                .await
            {
                tracing::warn!(version_id, %cleanup, "Cannot remove provisional TV container");
            }
            Err(error)
        }
    }
}

pub(super) fn normalized_community_rating(value: Option<f32>) -> Option<f32> {
    value.filter(|value| value.is_finite() && (0.0..=10.0).contains(value))
}

const STRIPPED_ENTITY_EXTRA_KEYS: [&str; 17] = [
    "LockData",
    "TmdbCollectionId",
    "TmdbCollectionName",
    "StrmTarget",
    "IntroStartTicks",
    "IntroEndTicks",
    "CreditsStartTicks",
    "SeriesPrimaryImageItemId",
    "SeriesPrimaryImageTag",
    "ParentPrimaryImageItemId",
    "ParentPrimaryImageTag",
    "ParentThumbItemId",
    "ParentThumbImageTag",
    "ParentLogoItemId",
    "ParentLogoImageTag",
    "ParentBackdropItemId",
    "ParentBackdropImageTags",
];

struct ExtractedInsertFields {
    entity_extra_data: JsonValue,
    version_extra_data: JsonValue,
    is_locked: bool,
    tmdb_collection_id: Option<String>,
    tmdb_collection_name: Option<String>,
    strm_target: Option<String>,
    intro_start_ticks: Option<i64>,
    intro_end_ticks: Option<i64>,
    credits_start_ticks: Option<i64>,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_insert_fields(row: &MediaItemInsert) -> ExtractedInsertFields {
    let mut entity_extra_data = if row.extra_data.is_object() {
        row.extra_data.clone()
    } else {
        serde_json::json!({})
    };
    let mut is_locked = row.is_locked;
    let mut tmdb_collection_id = non_empty_trimmed(row.tmdb_collection_id.as_deref());
    let mut tmdb_collection_name = non_empty_trimmed(row.tmdb_collection_name.as_deref());
    let mut strm_target = non_empty_trimmed(row.strm_target.as_deref());

    if let Some(obj) = entity_extra_data.as_object_mut() {
        if let Some(v) = obj.remove("LockData").and_then(|v| v.as_bool()) {
            is_locked = is_locked || v;
        }
        if let Some(v) = obj
            .remove("TmdbCollectionId")
            .and_then(|v| v.as_str().map(str::to_string))
            && tmdb_collection_id.is_none()
        {
            tmdb_collection_id = non_empty_trimmed(Some(&v));
        }
        if let Some(v) = obj
            .remove("TmdbCollectionName")
            .and_then(|v| v.as_str().map(str::to_string))
            && tmdb_collection_name.is_none()
        {
            tmdb_collection_name = non_empty_trimmed(Some(&v));
        }
        if let Some(v) = obj
            .remove("StrmTarget")
            .and_then(|v| v.as_str().map(str::to_string))
            && strm_target.is_none()
        {
            strm_target = non_empty_trimmed(Some(&v));
        }
        for key in STRIPPED_ENTITY_EXTRA_KEYS {
            obj.remove(key);
        }
    }

    let (intro_start_ticks, intro_end_ticks, credits_start_ticks) =
        extract_skip_marker_ticks(&row.chapters);

    ExtractedInsertFields {
        entity_extra_data,
        version_extra_data: serde_json::json!({}),
        is_locked,
        tmdb_collection_id,
        tmdb_collection_name,
        strm_target,
        intro_start_ticks,
        intro_end_ticks,
        credits_start_ticks,
    }
}

async fn sync_canonical_keys_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    canonical: &CanonicalVersion,
    replace_provider_ids: bool,
) -> AppResult<()> {
    let mut entities_to_sync = vec![canonical.entity_id];
    entities_to_sync.extend(canonical.locked_descendant_entity_ids.iter().copied());
    entities_to_sync.sort_unstable();
    entities_to_sync.dedup();
    // Separate surviving-target key upgrades from source re-identification:
    // - When redirecting onto an existing target B, `key_sync_extra` isolates any
    //   re-identified/conflicted source keys & children while target B's own
    //   enrichment (e.g. IMDb -> TMDB) uses `Enrich`.
    // - When staying on the source entity itself, manual re-identification or a
    //   conflicting NFO identity uses `Reidentify` so old work history never leaks.
    let sync_mode = if canonical.redirected_to_existing_entity {
        KeySyncMode::Enrich
    } else if replace_provider_ids || canonical.source_conflicted {
        KeySyncMode::Reidentify
    } else {
        KeySyncMode::Enrich
    };
    sync_locked_entities_user_data_keys(
        transaction,
        &entities_to_sync,
        &canonical.key_sync_extra,
        sync_mode,
    )
    .await
}

impl super::lookup::MigrationSeasonTarget {
    /// A later episode may be the first source of a number. Upgrade the
    /// season and its still-unnumbered children together, including children
    /// imported on previous pages, and migrate their fallback keys once.
    pub async fn supply_number(
        self,
        pool: &PgPool,
        series_id: i64,
        number: i32,
    ) -> AppResult<Self> {
        let mut tx = pool.begin().await?;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            r#"SELECT v.id, e.user_data_key
               FROM media_versions v JOIN media_entities e ON e.id = v.entity_id
               WHERE v.id IN ($1, $2)
               UNION ALL
               SELECT v.id, e.user_data_key
               FROM media_entities e JOIN media_versions v ON v.entity_id = e.id
               WHERE e.type = 'Episode' AND e.season_id = $1 AND e.series_id = $2
                 AND e.parent_index_number IS NULL AND NOT e.is_locked"#,
        )
        .bind(self.id)
        .bind(series_id)
        .fetch_all(&mut *tx)
        .await?;
        let scopes: Vec<_> = rows
            .iter()
            .filter_map(|(_, key)| user_data_key::cross_library_key_lock_scope(key))
            .collect();
        user_data_key::lock_udk_scopes_advisory(&mut tx, &scopes).await?;
        let ids: Vec<_> = rows.into_iter().map(|(id, _)| id).collect();
        let versions = lock_version_families(&mut tx, &ids, &[]).await?;
        let entities: Vec<_> = versions.iter().map(|v| v.entity_id).collect();
        let locked: Vec<_> = versions.iter().map(|v| v.id).collect();
        lock_entities_ordered(&mut tx, &entities).await?;
        if !version_membership_locked(&mut tx, &entities, &locked).await? {
            return Err(AppError::Conflict(
                "Season membership changed during number reconciliation".into(),
            ));
        }

        let season = sqlx::query_scalar::<_, i64>(
            r#"UPDATE media_entities e SET index_number = $3
               FROM media_versions v
               WHERE v.id = $1 AND v.is_synthetic AND e.id = v.entity_id
                 AND e.type = 'Season' AND e.series_id = $2
                 AND e.index_number IS NULL AND NOT e.is_locked
               RETURNING e.id"#,
        )
        .bind(self.id)
        .bind(series_id)
        .bind(number)
        .fetch_optional(&mut *tx)
        .await?;
        let effective_number = if let Some(season) = season {
            let mut changed: Vec<i64> = sqlx::query_scalar(
                r#"UPDATE media_entities SET parent_index_number = $3
                   WHERE id = ANY($4) AND type = 'Episode' AND season_id = $1 AND series_id = $2
                     AND parent_index_number IS NULL AND NOT is_locked
                   RETURNING id"#,
            )
            .bind(self.id)
            .bind(series_id)
            .bind(number)
            .bind(&entities)
            .fetch_all(&mut *tx)
            .await?;
            changed.push(season);
            sync_locked_entities_user_data_keys(
                &mut tx,
                &changed,
                &KeySyncExtra::default(),
                KeySyncMode::Enrich,
            )
            .await?;
            number
        } else {
            // A locked parent retains its catalog. A concurrently assigned
            // number wins over the incoming hint.
            sqlx::query_scalar::<_, i32>(
                r#"SELECT COALESCE(e.index_number, $3)
                   FROM media_versions v JOIN media_entities e ON e.id = v.entity_id
                   WHERE v.id = $1 AND v.is_synthetic AND e.type = 'Season' AND e.series_id = $2"#,
            )
            .bind(self.id)
            .bind(series_id)
            .bind(number)
            .fetch_one(&mut *tx)
            .await?
        };
        tx.commit().await?;
        Ok(Self {
            id: self.id,
            index_number: Some(effective_number),
        })
    }
}

/// Persist metadata and return the version that remains addressable after
/// identity resolution. For normal files this is `id`; a duplicate synthetic
/// Series/Season is collapsed into the canonical hierarchy version.
pub async fn update_metadata(pool: &PgPool, id: i64, row: &MediaItemUpdate) -> AppResult<i64> {
    let write = update_metadata_with_status(pool, id, row, false).await?;
    Ok(write.version_id)
}

impl MediaItemUpdate {
    /// Finalizing imported folders must honor locks on both a direct target
    /// and a survivor selected under canonical provider locks.
    pub async fn apply_migration(
        &self,
        pool: &PgPool,
        id: i64,
        hierarchy: bool,
    ) -> AppResult<MigrationWrite> {
        update_metadata_with_status(pool, id, self, hierarchy).await
    }
}

async fn update_metadata_with_status(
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

async fn lock_media_streams(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
) -> AppResult<Vec<JsonValue>> {
    // A probe never changes a version key. NO KEY UPDATE serializes stream
    // edits while allowing ownership checks on a concurrently promoted sibling.
    let streams = sqlx::query_scalar::<_, JsonValue>(
        "SELECT media_streams FROM media_versions WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    Ok(match streams {
        JsonValue::Array(streams) => streams,
        _ => Vec::new(),
    })
}

/// Probes retain even legacy path-only tracks. This broader preservation
/// rule must never be used to authorize a scanner deletion.
fn is_external_subtitle(stream: &JsonValue) -> bool {
    stream
        .get("Type")
        .and_then(JsonValue::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("Subtitle"))
        && (stream.get("IsExternal").and_then(JsonValue::as_bool) == Some(true)
            || stream
                .get("Path")
                .and_then(JsonValue::as_str)
                .is_some_and(|s| !s.is_empty()))
}

pub(super) fn merge_external_subtitles(probed: &JsonValue, existing: Vec<JsonValue>) -> JsonValue {
    let mut streams = probed.as_array().cloned().unwrap_or_default();
    let mut paths: std::collections::HashSet<_> = streams
        .iter()
        .filter_map(|s| s.get("Path")?.as_str().map(str::to_owned))
        .collect();
    let mut indices: std::collections::HashSet<_> = streams
        .iter()
        .filter_map(|s| s.get("Index")?.as_i64())
        .collect();
    let mut next = indices.iter().copied().max().unwrap_or(-1) + 1;
    for mut subtitle in existing.into_iter().filter(is_external_subtitle) {
        if let Some(path) = subtitle.get("Path").and_then(JsonValue::as_str)
            && !paths.insert(path.to_owned())
        {
            continue;
        }
        // Preserve a client-visible subtitle index unless the new probe uses it.
        if !subtitle
            .get("Index")
            .and_then(JsonValue::as_i64)
            .is_some_and(|index| indices.insert(index))
        {
            while !indices.insert(next) {
                next += 1;
            }
            subtitle["Index"] = JsonValue::from(next);
            next += 1;
        }
        streams.push(subtitle);
    }
    JsonValue::Array(streams)
}

pub(super) fn sync_source_streams(sources: &mut JsonValue, streams: &JsonValue) {
    if let Some(sources) = sources.as_array_mut() {
        for source in sources.iter_mut().filter_map(JsonValue::as_object_mut) {
            source.insert("MediaStreams".into(), streams.clone());
        }
    }
}

fn is_managed_subtitle_stream(stream: &JsonValue, managed_subtitles_dir: Option<&Path>) -> bool {
    if stream.get("LinlangManaged").and_then(JsonValue::as_bool) == Some(true) {
        return true;
    }
    let Some(path) = stream
        .get("Path")
        .and_then(JsonValue::as_str)
        .map(Path::new)
    else {
        return false;
    };
    match managed_subtitles_dir {
        Some(dir) => path.starts_with(dir),
        // Legacy callers without a configured data directory must conservatively
        // preserve potential uploads under any subtitles directory.
        None => path.ancestors().any(|parent| parent.ends_with("subtitles")),
    }
}

fn is_scanner_subtitle_stream(stream: &JsonValue, managed_subtitles_dir: Option<&Path>) -> bool {
    stream.get("Type").and_then(JsonValue::as_str) == Some("Subtitle")
        && stream.get("IsExternal").and_then(JsonValue::as_bool) == Some(true)
        && !is_managed_subtitle_stream(stream, managed_subtitles_dir)
}

/// Compare the batch projection before taking a lock, then check the current
/// row again under FOR UPDATE. Uploads and probes can occur between the two.
fn existing_external_subtitles_differ(
    existing: &[JsonValue],
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> bool {
    let scanner_owned =
        |stream: &JsonValue| is_scanner_subtitle_stream(stream, managed_subtitles_dir);
    let mut missing: HashSet<_> = desired
        .iter()
        .filter(|stream| scanner_owned(stream))
        .filter_map(|stream| stream.get("Path")?.as_str())
        .collect();
    let mut siblings = existing.iter().filter(|stream| scanner_owned(stream));
    if missing.is_empty() {
        return siblings.next().is_some();
    }

    // A sibling may have inherited an index now occupied by a managed or
    // embedded stream. Only the sibling may be reassigned on this scan.
    let mut reserved: HashSet<_> = existing
        .iter()
        .filter(|stream| !scanner_owned(stream))
        .filter_map(|stream| stream.get("Index")?.as_i64())
        .collect();
    for stream in siblings {
        let (Some(path), Some(index)) = (stream["Path"].as_str(), stream["Index"].as_i64()) else {
            return true;
        };
        if !missing.remove(path) || !reserved.insert(index) {
            return true;
        }
    }
    !missing.is_empty()
}

fn reconcile_external_subtitle_streams(
    existing: &[JsonValue],
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> Option<Vec<JsonValue>> {
    if !existing_external_subtitles_differ(existing, desired, managed_subtitles_dir) {
        return None;
    }

    let mut result = Vec::with_capacity(existing.len());
    let mut previous_indices = HashMap::new();
    for stream in existing {
        if !is_scanner_subtitle_stream(stream, managed_subtitles_dir) {
            result.push(stream.clone());
            continue;
        }
        if let (Some(path), Some(index)) = (stream["Path"].as_str(), stream["Index"].as_i64()) {
            previous_indices.insert(path, index);
        }
    }

    // Reserve embedded and managed indices first, then stable sibling indices.
    let mut used: HashSet<_> = result.iter().filter_map(|s| s["Index"].as_i64()).collect();
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for stream in desired
        .iter()
        .filter(|stream| is_scanner_subtitle_stream(stream, managed_subtitles_dir))
    {
        let Some(path) = stream["Path"].as_str().filter(|path| seen.insert(*path)) else {
            continue;
        };
        let Some(index) = previous_indices
            .get(path)
            .copied()
            .filter(|index| used.insert(*index))
        else {
            pending.push(stream.clone());
            continue;
        };
        let mut updated = stream.clone();
        updated["Index"] = JsonValue::from(index);
        result.push(updated);
    }

    let mut next = used.iter().copied().max().unwrap_or(-1);
    for mut stream in pending {
        loop {
            next = next.checked_add(1).unwrap_or(0);
            if used.insert(next) {
                break;
            }
        }
        stream["Index"] = JsonValue::from(next);
        result.push(stream);
    }
    Some(result)
}

impl super::ScannerMediaItemRow {
    /// Sync sibling subtitles only when their paths or indices need reconciliation.
    pub async fn sync_external_subtitles(
        &self,
        pool: &PgPool,
        desired: &[JsonValue],
        managed_subtitles_dir: &Path,
    ) -> AppResult<bool> {
        let existing = self
            .media_streams
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let dir = Some(managed_subtitles_dir);
        if !existing_external_subtitles_differ(existing, desired, dir) {
            return Ok(false);
        }
        sync_scanner_subtitles(pool, self.id, desired, dir).await
    }
}

/// Compatibility entry point for callers without a scanner projection.
pub async fn sync_external_subtitles(
    pool: &PgPool,
    version_id: i64,
    desired: &[JsonValue],
) -> AppResult<bool> {
    sync_scanner_subtitles(pool, version_id, desired, None).await
}

async fn sync_scanner_subtitles(
    pool: &PgPool,
    version_id: i64,
    desired: &[JsonValue],
    managed_subtitles_dir: Option<&Path>,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let Some((mut sources, streams)): Option<(JsonValue, JsonValue)> = sqlx::query_as(
        "SELECT media_sources, media_streams FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.commit().await?;
        return Ok(false);
    };
    let existing = match streams {
        JsonValue::Array(arr) => arr,
        _ => Vec::new(),
    };
    let Some(updated_streams) =
        reconcile_external_subtitle_streams(&existing, desired, managed_subtitles_dir)
    else {
        tx.commit().await?;
        return Ok(false);
    };
    let streams_json = JsonValue::Array(updated_streams);
    sync_source_streams(&mut sources, &streams_json);
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, media_streams = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(version_id)
    .bind(&sources)
    .bind(&streams_json)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_media_info(
    pool: &PgPool,
    id: i64,
    media_sources: &JsonValue,
    media_streams: &JsonValue,
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    width: Option<i32>,
    height: Option<i32>,
    average_frame_rate: Option<f32>,
    container: Option<&str>,
    size: Option<i64>,
    run_time_ticks: Option<i64>,
) -> AppResult<()> {
    // A successful probe can only promote this row. Clearing a runtime can
    // instead promote any sibling, which must be locked before the entity.
    let mut tx = if run_time_ticks.is_some() {
        pool.begin().await?
    } else {
        begin_version_change(pool, &[id]).await?
    };
    let existing = lock_media_streams(&mut tx, id).await?;
    let merged = merge_external_subtitles(media_streams, existing);
    let mut sources = media_sources.clone();
    if merged != *media_streams {
        sync_source_streams(&mut sources, &merged);
    }
    sqlx::query(
        r#"UPDATE media_versions SET
               media_sources=$2, media_streams=$3,
               video_codec=$4, audio_codec=$5,
               width=$6, height=$7, average_frame_rate=$8,
               container=$9, size=$10, run_time_ticks=$11,
               date_modified=NOW()
           WHERE id=$1"#,
    )
    .bind(id)
    .bind(&sources)
    .bind(&merged)
    .bind(video_codec)
    .bind(audio_codec)
    .bind(width)
    .bind(height)
    .bind(average_frame_rate)
    .bind(container)
    .bind(size)
    .bind(run_time_ticks)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Persist probed technical metadata into `media_versions`, preserving any
/// existing external subtitle streams (scanner sidecars or user uploads) so
/// probing never wipes them out.
pub async fn persist_probed_media(
    pool: &PgPool,
    id: i64,
    fields: &emby_core::media_info::ProbedMediaFields,
) -> AppResult<()> {
    update_media_info(
        pool,
        id,
        &fields.media_sources,
        &fields.media_streams,
        fields.video_codec.as_deref(),
        fields.audio_codec.as_deref(),
        fields.width,
        fields.height,
        fields.frame_rate,
        fields.container.as_deref(),
        fields.size,
        fields.run_time_ticks,
    )
    .await
}

/// Clear stored technical media info on a physical version (e.g. when a local
/// media file is replaced in-place with a different file size) so subsequent
/// scan or on-demand playback re-probes fresh codecs, dimensions, and streams.
pub async fn invalidate_media_info_for_version(pool: &PgPool, id: i64) -> AppResult<()> {
    let mut tx = begin_version_change(pool, &[id]).await?;
    let mut streams = lock_media_streams(&mut tx, id).await?;
    streams.retain(is_external_subtitle);
    sqlx::query(
        r#"UPDATE media_versions SET
               media_sources = '[]'::jsonb,
               media_streams = $2,
               video_codec = NULL,
               audio_codec = NULL,
               width = NULL,
               height = NULL,
               average_frame_rate = NULL,
               container = NULL,
               size = NULL,
               run_time_ticks = NULL,
               extra_data = COALESCE(extra_data, '{}'::jsonb) - 'ChaptersProbedEmpty',
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(JsonValue::Array(streams))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

fn extract_skip_marker_ticks(chapters: &JsonValue) -> (Option<i64>, Option<i64>, Option<i64>) {
    let Some(entries) = chapters.as_array() else {
        return (None, None, None);
    };
    let mut intro_start: Option<i64> = None;
    let mut intro_end: Option<i64> = None;
    let mut credits_start: Option<i64> = None;
    for entry in entries {
        let Some(marker_type) = entry.get("MarkerType").and_then(JsonValue::as_str) else {
            continue;
        };
        let ticks = entry.get("StartPositionTicks").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        });
        let Some(ticks) = ticks.filter(|t| *t >= 0) else {
            continue;
        };
        if marker_type.eq_ignore_ascii_case("IntroStart") {
            intro_start = Some(intro_start.map_or(ticks, |cur| cur.min(ticks)));
        } else if marker_type.eq_ignore_ascii_case("IntroEnd") {
            intro_end = Some(intro_end.map_or(ticks, |cur| cur.min(ticks)));
        } else if marker_type.eq_ignore_ascii_case("CreditsStart") {
            credits_start = Some(credits_start.map_or(ticks, |cur| cur.min(ticks)));
        }
    }
    (intro_start, intro_end, credits_start)
}

/// Replace chapter/marker information already extracted by another trusted
/// media server. This deliberately updates the physical version rather than
/// shared work metadata because chapter offsets may differ between versions,
/// while keeping typed skip-marker columns synchronized for indexed lookups.
pub async fn update_chapters(pool: &PgPool, id: i64, chapters: &JsonValue) -> AppResult<()> {
    write_chapters(pool, id, chapters, extract_skip_marker_ticks(chapters)).await
}

async fn write_chapters<'e, E>(
    executor: E,
    id: i64,
    chapters: &JsonValue,
    (intro_start, intro_end, credits_start): (Option<i64>, Option<i64>, Option<i64>),
) -> AppResult<()>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    sqlx::query(
        r#"UPDATE media_versions
           SET chapters = $2,
               intro_start_ticks = $3,
               intro_end_ticks = $4,
               credits_start_ticks = $5,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(chapters)
    .bind(intro_start)
    .bind(intro_end)
    .bind(credits_start)
    .execute(executor)
    .await?;
    Ok(())
}

fn is_skip_marker_entry(entry: &JsonValue) -> bool {
    entry
        .get("MarkerType")
        .and_then(JsonValue::as_str)
        .is_some_and(|marker_type| {
            marker_type.eq_ignore_ascii_case("IntroStart")
                || marker_type.eq_ignore_ascii_case("IntroEnd")
                || marker_type.eq_ignore_ascii_case("CreditsStart")
        })
}

fn normalize_chapter_entries(entries: &mut [JsonValue]) {
    entries.sort_by_key(|entry| {
        entry
            .get("StartPositionTicks")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0)
    });
    for (index, entry) in entries.iter_mut().enumerate() {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("ChapterIndex".into(), serde_json::json!(index as i32));
        }
    }
}

/// Atomically replace ordinary `Chapter` entries (including `ImagePath`) on a
/// physical version while preserving existing `IntroStart` / `IntroEnd` /
/// `CreditsStart` skip markers.
pub async fn merge_chapter_images(
    pool: &PgPool,
    id: i64,
    chapter_entries: &[JsonValue],
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let Some(existing_chapters) = sqlx::query_scalar::<_, JsonValue>(
        "SELECT chapters FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };

    let mut merged: Vec<JsonValue> = existing_chapters
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(is_skip_marker_entry)
        .collect();
    merged.extend(chapter_entries.iter().cloned());
    normalize_chapter_entries(&mut merged);

    sqlx::query(
        r#"UPDATE media_versions
           SET chapters = $2,
               extra_data = COALESCE(extra_data, '{}'::jsonb) - 'ChaptersProbedEmpty',
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(JsonValue::Array(merged))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Record that chapter extraction already ran for this physical version and
/// found no embedded chapters, so scheduled preview sweeps do not repeatedly
/// spawn FFmpeg on chapterless videos until the file itself changes.
pub async fn mark_chapters_probed_empty(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_versions
           SET extra_data = COALESCE(extra_data, '{}'::jsonb) || '{"ChaptersProbedEmpty": true}'::jsonb,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically merge detected intro/credits markers into `media_versions.chapters`
/// and `media_versions.extra_data` without dropping `ImagePath` or other
/// chapter fields, and without copying entity-level `extra_data` into
/// `media_versions.extra_data`.
pub async fn merge_intro_markers(
    pool: &PgPool,
    id: i64,
    intro: Option<(i64, i64)>,
    credits_start: Option<i64>,
) -> AppResult<bool> {
    let valid_intro = intro.filter(|(start, end)| end > start);
    if valid_intro.is_none() && credits_start.is_none() {
        return Ok(false);
    }

    let mut tx = pool.begin().await?;
    let Some(existing_chapters) = sqlx::query_scalar::<_, JsonValue>(
        "SELECT chapters FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };

    let mut chapters: Vec<JsonValue> = if existing_chapters.is_null() {
        Vec::new()
    } else if let Some(array) = existing_chapters.as_array() {
        array
            .iter()
            .filter(|entry| !is_skip_marker_entry(entry))
            .cloned()
            .collect()
    } else {
        tx.rollback().await?;
        return Err(emby_core::error::AppError::InternalError(format!(
            "Corrupt chapters JSONB for item {id}; aborting marker update"
        )));
    };

    let (intro_start, intro_end) = match valid_intro {
        Some((start, end)) => {
            chapters.push(serde_json::json!({
                "StartPositionTicks": start,
                "Name": "IntroStart",
                "MarkerType": "IntroStart",
            }));
            chapters.push(serde_json::json!({
                "StartPositionTicks": end,
                "Name": "IntroEnd",
                "MarkerType": "IntroEnd",
            }));
            (Some(start), Some(end))
        }
        None => (None, None),
    };
    if let Some(start) = credits_start {
        chapters.push(serde_json::json!({
            "StartPositionTicks": start,
            "Name": "CreditsStart",
            "MarkerType": "CreditsStart",
        }));
    }
    normalize_chapter_entries(&mut chapters);

    write_chapters(
        &mut *tx,
        id,
        &JsonValue::Array(chapters),
        (intro_start, intro_end, credits_start),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Patch the latest sources so a scan cannot restore stale nested MediaStreams.
pub async fn update_strm_target(
    pool: &PgPool,
    id: i64,
    strm_target: &str,
    edit_sources: impl FnOnce(&JsonValue) -> JsonValue,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let sources = sqlx::query_scalar::<_, JsonValue>(
        "SELECT media_sources FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    sqlx::query(
        "UPDATE media_versions SET strm_target = $2, media_sources = $3, date_modified = NOW()
         WHERE id = $1",
    )
    .bind(id)
    .bind(strm_target)
    .bind(edit_sources(&sources))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Result of an in-place same-library path migration for a renamed file or directory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RenamedPathOutcome {
    pub migrated_count: usize,
    pub affected_ids: Vec<i64>,
    pub conflicted: bool,
}

fn rewrite_media_sources_path(sources: &mut JsonValue, old_path: &str, new_path: &str) {
    if let Some(arr) = sources.as_array_mut() {
        for source in arr.iter_mut().filter_map(JsonValue::as_object_mut) {
            if source
                .get("Path")
                .and_then(JsonValue::as_str)
                .is_some_and(|p| p == old_path)
            {
                source.insert("Path".into(), JsonValue::String(new_path.to_string()));
            }
        }
    }
}

pub(crate) fn rewrite_directory_child_path(
    current: &str,
    old_dir: &str,
    new_dir: &str,
) -> Option<String> {
    let old_trimmed = old_dir.trim_end_matches('/');
    let new_trimmed = new_dir.trim_end_matches('/');
    if current == old_trimmed || current == old_dir {
        return Some(new_trimmed.to_string());
    }
    let old_prefix = if old_trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("{old_trimmed}/")
    };
    let suffix = current.strip_prefix(&old_prefix)?;
    if new_trimmed.is_empty() {
        Some(format!("/{suffix}"))
    } else {
        Some(format!("{new_trimmed}/{suffix}"))
    }
}

/// Update a single renamed media file's `path` in-place within `library_id` so
/// its version ID, `user_item_data`, playlist/collection links, and metadata are
/// preserved across file renames and same-library moves.
pub async fn migrate_renamed_file_path(
    pool: &PgPool,
    library_id: i64,
    old_path: &str,
    new_path: &str,
) -> AppResult<RenamedPathOutcome> {
    if old_path == new_path {
        return Ok(RenamedPathOutcome::default());
    }
    let mut tx = pool.begin().await?;
    let existing: Option<(i64, JsonValue, Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT id, media_sources, container, strm_target
           FROM media_versions
           WHERE library_id = $1 AND path = $2
           FOR UPDATE"#,
    )
    .bind(library_id)
    .bind(old_path)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, mut media_sources, container, strm_target)) = existing else {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    };

    let target_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM media_versions WHERE library_id = $1 AND path = $2 AND id <> $3)",
    )
    .bind(library_id)
    .bind(new_path)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if target_exists {
        tx.rollback().await?;
        return Ok(RenamedPathOutcome {
            conflicted: true,
            ..Default::default()
        });
    }

    rewrite_media_sources_path(&mut media_sources, old_path, new_path);
    let next_container = if strm_target.is_some() {
        container
    } else {
        std::path::Path::new(new_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .or(container)
    };

    sqlx::query(
        r#"UPDATE media_versions
           SET path = $2,
               media_sources = $3,
               container = $4,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(new_path)
    .bind(&media_sources)
    .bind(&next_container)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(RenamedPathOutcome {
        migrated_count: 1,
        affected_ids: vec![id],
        conflicted: false,
    })
}

/// Batch-update `path` for all rows in `library_id` at or beneath `old_dir` to
/// their corresponding paths under `new_dir` inside one transaction, preserving
/// all version IDs, watch progress, favorites, playlists, and collections.
pub async fn migrate_renamed_directory_paths(
    pool: &PgPool,
    library_id: i64,
    old_dir: &str,
    new_dir: &str,
) -> AppResult<RenamedPathOutcome> {
    let old_trimmed = old_dir.trim_end_matches('/');
    let new_trimmed = new_dir.trim_end_matches('/');
    if old_trimmed.is_empty() || new_trimmed.is_empty() || old_trimmed == new_trimmed {
        return Ok(RenamedPathOutcome::default());
    }
    let pattern = super::lookup::directory_like_pattern(old_trimmed);

    let mut tx = pool.begin().await?;
    let rows: Vec<(i64, String, JsonValue)> = sqlx::query_as(
        r#"SELECT id, path, media_sources
           FROM media_versions
           WHERE library_id = $1
             AND path IS NOT NULL
             AND (path = $2 OR path LIKE $3 ESCAPE '\')
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(library_id)
    .bind(old_trimmed)
    .bind(&pattern)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    }

    let mut planned: Vec<(i64, String, String, JsonValue)> = Vec::with_capacity(rows.len());
    let mut moving_ids: Vec<i64> = Vec::with_capacity(rows.len());
    let mut new_paths_set: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(rows.len());
    let mut old_paths_set: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(rows.len());

    for (id, old_path, mut media_sources) in rows {
        let Some(new_path) = rewrite_directory_child_path(&old_path, old_trimmed, new_trimmed)
        else {
            continue;
        };
        if !new_paths_set.insert(new_path.clone()) {
            tx.rollback().await?;
            return Ok(RenamedPathOutcome {
                conflicted: true,
                ..Default::default()
            });
        }
        old_paths_set.insert(old_path.clone());
        moving_ids.push(id);
        rewrite_media_sources_path(&mut media_sources, &old_path, &new_path);
        planned.push((id, old_path, new_path, media_sources));
    }

    if planned.is_empty() {
        tx.commit().await?;
        return Ok(RenamedPathOutcome::default());
    }

    let new_paths_vec: Vec<String> = planned.iter().map(|(_, _, np, _)| np.clone()).collect();
    let external_conflict: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(
               SELECT 1 FROM media_versions
               WHERE library_id = $1
                 AND path = ANY($2)
                 AND NOT (id = ANY($3))
           )"#,
    )
    .bind(library_id)
    .bind(&new_paths_vec)
    .bind(&moving_ids)
    .fetch_one(&mut *tx)
    .await?;
    if external_conflict {
        tx.rollback().await?;
        return Ok(RenamedPathOutcome {
            conflicted: true,
            ..Default::default()
        });
    }

    // If any target path overlaps an old path within the same moving batch,
    // stage through a unique sentinel prefix first to avoid transient unique-index conflicts.
    let has_internal_overlap = planned
        .iter()
        .any(|(_, _, np, _)| old_paths_set.contains(np));
    if has_internal_overlap {
        let stage_prefix = format!("\0rename:{}:", Uuid::new_v4());
        for (id, _, new_path, _) in &planned {
            let staged = format!("{stage_prefix}{new_path}");
            sqlx::query("UPDATE media_versions SET path = $2 WHERE id = $1")
                .bind(id)
                .bind(&staged)
                .execute(&mut *tx)
                .await?;
        }
    }

    let mut affected_ids = Vec::with_capacity(planned.len());
    for (id, _, new_path, media_sources) in &planned {
        sqlx::query(
            "UPDATE media_versions SET path = $2, media_sources = $3, date_modified = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(new_path)
        .bind(media_sources)
        .execute(&mut *tx)
        .await?;
        affected_ids.push(*id);
    }

    tx.commit().await?;
    Ok(RenamedPathOutcome {
        migrated_count: planned.len(),
        affected_ids,
        conflicted: false,
    })
}

/// Update the stored path on a version row (e.g. binding a synthetic Series or
/// Season container to its canonical library folder path).
pub async fn update_version_path(pool: &PgPool, id: i64, path: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_versions SET path = $2, date_modified = NOW() WHERE id = $1 AND path IS DISTINCT FROM $2",
    )
    .bind(id)
    .bind(path)
    .execute(pool)
    .await?;
    Ok(())
}

fn merge_entity_extra_data(
    existing: &JsonValue,
    patch: Option<&JsonValue>,
    strip_keys: &[&str],
) -> JsonValue {
    let mut obj = existing.as_object().cloned().unwrap_or_default();
    for key in strip_keys {
        obj.remove(*key);
    }
    if let Some(patch_obj) = patch.and_then(JsonValue::as_object) {
        for (key, value) in patch_obj {
            obj.insert(key.clone(), value.clone());
        }
    }
    JsonValue::Object(obj)
}

/// Update the scanner-derived display name without touching scraped metadata.
///
/// This is used when a pre-existing `.strm` filename was URL-escaped before
/// Linlang learned to decode it during library discovery.
pub async fn update_scanned_display_name(pool: &PgPool, id: i64, name: &str) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let current: Option<(i64, Option<String>, JsonValue)> = sqlx::query_as(
        r#"SELECT entity.id, entity.original_title, entity.extra_data
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1
           FOR NO KEY UPDATE OF entity"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((entity_id, original_title, extra_data)) = current {
        let sort_name = name.to_lowercase();
        let (search_text, pinyin_sort_name) =
            crate::repo::search_index::entity_search_and_sort_keys(
                name,
                original_title.as_deref(),
                Some(&sort_name),
                &extra_data,
            );
        sqlx::query(
            r#"UPDATE media_entities SET
                   name = $2,
                   sort_name = $3,
                   search_text = $4,
                   pinyin_sort_name = $5,
                   date_modified = NOW()
               WHERE id = $1"#,
        )
        .bind(entity_id)
        .bind(name)
        .bind(&sort_name)
        .bind(&search_text)
        .bind(&pinyin_sort_name)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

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

#[derive(Debug, Default)]
pub struct DeletedMediaCleanup {
    pub media_paths: Vec<String>,
    pub version_ids: Vec<i64>,
    pub entity_ids: Vec<i64>,
    pub image_paths: Vec<String>,
}

pub async fn delete(pool: &PgPool, id: i64) -> AppResult<DeletedMediaCleanup> {
    delete_many(pool, &[id]).await
}

/// Remove a scanner reconciliation batch in one transaction.  Versions can
/// share an entity or a presentation, so cleanup remains conditional on there
/// being no surviving version.  Keeping all three deletion stages in the same
/// transaction avoids both per-file commits and transient orphan rows.
pub async fn delete_many(pool: &PgPool, ids: &[i64]) -> AppResult<DeletedMediaCleanup> {
    delete_candidates(pool, ids, None).await
}

/// Only reconcile paths that still match the scanner's snapshot after locking.
/// A rename or a disappearing version is a successful no-op for that candidate.
pub async fn delete_many_matching_paths(
    pool: &PgPool,
    candidates: &[(i64, String)],
) -> AppResult<DeletedMediaCleanup> {
    let ids: Vec<_> = candidates.iter().map(|(id, _)| *id).collect();
    let paths = candidates
        .iter()
        .map(|(id, path)| (*id, path.as_str()))
        .collect();
    delete_candidates(pool, &ids, Some(&paths)).await
}

async fn delete_candidates(
    pool: &PgPool,
    ids: &[i64],
    paths: Option<&HashSet<(i64, &str)>>,
) -> AppResult<DeletedMediaCleanup> {
    if ids.is_empty() {
        return Ok(DeletedMediaCleanup::default());
    }
    loop {
        let mut tx = pool.begin().await?;
        let deletion = lock_deletion_versions(&mut tx, ids, paths, &[]).await?;
        if !deletion.lock_parents(&mut tx, None, Vec::new()).await? {
            tx.rollback().await?;
            continue;
        }
        let cleanup = deletion.execute(&mut tx).await?;
        tx.commit().await?;
        return Ok(cleanup);
    }
}

#[derive(Default)]
struct LockedDeletion {
    versions: Vec<LockedVersion>,
    targets: Vec<(i64, i64)>,
}

async fn lock_deletion_versions(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[i64],
    paths: Option<&HashSet<(i64, &str)>>,
    parent_ids: &[i64],
) -> AppResult<LockedDeletion> {
    let rows = lock_version_families(tx, ids, parent_ids).await?;
    let requested: HashSet<_> = ids.iter().copied().collect();
    let targets: Vec<_> = rows
        .iter()
        .filter(|v| requested.contains(&v.id))
        .filter(|v| {
            paths.is_none_or(|paths| {
                v.path
                    .as_deref()
                    .is_some_and(|p| paths.contains(&(v.id, p)))
            })
        })
        .map(|v| (v.id, v.entity_id))
        .collect();
    let affected: HashSet<_> = targets.iter().map(|&(_, entity)| entity).collect();
    let versions = rows
        .into_iter()
        .filter(|v| affected.contains(&v.entity_id))
        .collect();
    Ok(LockedDeletion { versions, targets })
}

impl LockedDeletion {
    async fn lock_parents(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        destination: Option<i64>,
        mut entities: Vec<i64>,
    ) -> AppResult<bool> {
        let presentations: Vec<_> = self
            .versions
            .iter()
            .map(|v| v.presentation_id)
            .chain(destination)
            .collect();
        lock_presentations_ordered(tx, &presentations).await?;
        let affected: Vec<_> = self.targets.iter().map(|t| t.1).collect();
        entities.extend_from_slice(&affected);
        lock_entities_ordered(tx, &entities).await?;
        if affected.is_empty() {
            return Ok(true);
        }
        // A sibling may have joined while we waited. Retry from the version
        // tier instead of acquiring a late lock when promoting the survivor.
        let locked: Vec<_> = self.versions.iter().map(|v| v.id).collect();
        version_membership_locked(tx, &affected, &locked).await
    }

    async fn execute(&self, tx: &mut Transaction<'_, Postgres>) -> AppResult<DeletedMediaCleanup> {
        if self.targets.is_empty() {
            return Ok(DeletedMediaCleanup::default());
        }
        delete_many_in_locked_tx(tx, &self.versions, &self.targets).await
    }
}

async fn delete_many_in_locked_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    entity_versions: &[LockedVersion],
    targets: &[(i64, i64)],
) -> AppResult<DeletedMediaCleanup> {
    let ids: Vec<_> = targets.iter().map(|&(id, _)| id).collect();
    let requested_set: HashSet<_> = ids.iter().copied().collect();

    // For any entity that retains at least one surviving sibling version, pick
    // the exact sibling that `refresh_media_entity_primary_version` will
    // promote and migrate sessions / activity_log before `DELETE FROM media_versions`.
    let mut survivors_by_entity: HashMap<i64, (bool, i64)> = HashMap::new();
    for version in entity_versions {
        let ver_id = version.id;
        if requested_set.contains(&ver_id) {
            continue;
        }
        let candidate_rank = (version.run_time_ticks.is_none(), ver_id);
        survivors_by_entity
            .entry(version.entity_id)
            .and_modify(|current| *current = (*current).min(candidate_rank))
            .or_insert(candidate_rank);
    }
    let mut migrate_old_ids = Vec::new();
    let mut migrate_new_ids = Vec::new();
    for &(deleted_id, entity_id) in targets {
        if let Some(&(_, survivor_id)) = survivors_by_entity.get(&entity_id) {
            migrate_old_ids.push(deleted_id);
            migrate_new_ids.push(survivor_id);
        }
    }
    migrate_version_references(transaction, &migrate_old_ids, &migrate_new_ids).await?;

    #[derive(sqlx::FromRow)]
    struct DeletedVersion {
        id: i64,
        entity_id: i64,
        presentation_id: i64,
        path: Option<String>,
    }
    let deleted: Vec<DeletedVersion> = sqlx::query_as(
        r#"DELETE FROM media_versions WHERE id = ANY($1)
           RETURNING id, entity_id, presentation_id, path"#,
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await?;
    debug_assert!(!deleted.is_empty());

    let presentation_ids: Vec<i64> = deleted
        .iter()
        .map(|version| version.presentation_id)
        .collect();
    sqlx::query(
        r#"DELETE FROM media_presentations presentation
           WHERE presentation.id = ANY($1)
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version
                  WHERE version.presentation_id = presentation.id
             )"#,
    )
    .bind(&presentation_ids)
    .execute(&mut **transaction)
    .await?;

    let entity_ids: Vec<i64> = deleted.iter().map(|version| version.entity_id).collect();
    let removed_entities: Vec<i64> = sqlx::query_scalar(
        r#"DELETE FROM media_entities entity
           WHERE entity.id = ANY($1)
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
             )
           RETURNING entity.id"#,
    )
    .bind(&entity_ids)
    .fetch_all(&mut **transaction)
    .await?;
    let deleted_image_paths: Vec<String> = if removed_entities.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = ANY($1) RETURNING path",
        )
        .bind(&removed_entities)
        .fetch_all(&mut **transaction)
        .await?
    };
    // Imported artwork is content-addressed and can be shared by multiple
    // entities, user avatars, or person records. Delete only files with no
    // surviving DB reference after this batch.
    let unreferenced_image_paths = if deleted_image_paths.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            r#"SELECT DISTINCT candidate.path
               FROM UNNEST($1::text[]) AS candidate(path)
               WHERE NULLIF(candidate.path, '') IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM images image WHERE image.path = candidate.path)
                 AND NOT EXISTS (SELECT 1 FROM user_images ui WHERE ui.path = candidate.path)
                 AND NOT EXISTS (
                     SELECT 1 FROM people person
                      WHERE person.image_path = candidate.path
                        AND person.image_path IS NOT NULL
                        AND person.image_path <> ''
                 )"#,
        )
        .bind(&deleted_image_paths)
        .fetch_all(&mut **transaction)
        .await?
    };

    Ok(DeletedMediaCleanup {
        version_ids: deleted.iter().map(|version| version.id).collect(),
        media_paths: deleted
            .into_iter()
            .filter_map(|version| version.path)
            .collect(),
        entity_ids: removed_entities,
        image_paths: unreferenced_image_paths,
    })
}

/// Atomically verify and delete orphaned synthetic TV `Season` or `Series` rows
/// inside a single transaction, locking candidate version/presentation/entity
/// rows and re-checking `NOT EXISTS` before deletion so a concurrent episode
/// insert can never have its parent container deleted out from under it.
pub async fn delete_orphaned_synthetic_tv_containers(
    pool: &PgPool,
    library_id: i64,
    container_type: &str,
    candidate_ids: Option<&[i64]>,
) -> AppResult<DeletedMediaCleanup> {
    let child_link_col = match container_type {
        "Season" => "season_id",
        "Series" => "series_id",
        _ => return Ok(DeletedMediaCleanup::default()),
    };
    if let Some(ids) = candidate_ids
        && ids.is_empty()
    {
        return Ok(DeletedMediaCleanup::default());
    }

    loop {
        let mut tx = pool.begin().await?;
        let ids = orphaned_tv_ids(
            &mut tx,
            library_id,
            container_type,
            child_link_col,
            candidate_ids,
        )
        .await?;
        if ids.is_empty() {
            tx.commit().await?;
            return Ok(DeletedMediaCleanup::default());
        }
        let mut deletion = lock_deletion_versions(&mut tx, &ids, None, &[]).await?;
        if !deletion.lock_parents(&mut tx, None, Vec::new()).await? {
            tx.rollback().await?;
            continue;
        }
        // Verify the type and absence of children after taking the parent
        // locks. Only a verified subset may be passed to reference migration.
        let verified = orphaned_tv_ids(
            &mut tx,
            library_id,
            container_type,
            child_link_col,
            Some(&ids),
        )
        .await?;
        let verified: HashSet<_> = verified.into_iter().collect();
        deletion.targets.retain(|(id, _)| verified.contains(id));
        let cleanup = deletion.execute(&mut tx).await?;
        tx.commit().await?;
        return Ok(cleanup);
    }
}

async fn orphaned_tv_ids(
    tx: &mut Transaction<'_, Postgres>,
    library_id: i64,
    container_type: &str,
    child_link_col: &'static str,
    candidate_ids: Option<&[i64]>,
) -> AppResult<Vec<i64>> {
    Ok(sqlx::query_scalar(trusted_sql!(
        r#"SELECT version.id
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND entity.type = $2
             AND version.is_synthetic = TRUE
             AND ($3::bigint[] IS NULL OR version.id = ANY($3))
             AND NOT EXISTS (
                 SELECT 1
                 FROM media_entities child
                 WHERE child.library_id = $1
                   AND (child.parent_id = version.id OR child.{child_link_col} = version.id)
             )
           ORDER BY version.id"#
    ))
    .bind(library_id)
    .bind(container_type)
    .bind(candidate_ids)
    .fetch_all(&mut **tx)
    .await?)
}

/// Trim the current JSON in one statement so a concurrent probe or subtitle
/// edit cannot be undone by a stale copy of the primary media source.
pub async fn remove_alternate_media_sources(pool: &PgPool, id: i64) -> AppResult<bool> {
    let result = sqlx::query(
        r#"UPDATE media_versions
           SET media_sources = jsonb_build_array(media_sources->0), date_modified = NOW()
           WHERE id = $1 AND jsonb_typeof(media_sources) = 'array'
             AND media_sources->1 IS NOT NULL"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Reset scraped metadata columns across all entities referenced by `item_ids`,
/// clearing `media_entity_provider_ids` in the same transaction so reset items
/// do not retain phantom provider identities or block future scrapes.
pub async fn reset_metadata_fields_for_versions(pool: &PgPool, item_ids: &[i64]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let targets: Vec<(i64, i64, i64)> = sqlx::query_as(
        r#"SELECT id, presentation_id, entity_id
           FROM media_versions
           WHERE id = ANY($1)
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(item_ids)
    .fetch_all(&mut *tx)
    .await?;
    if targets.is_empty() {
        tx.commit().await?;
        return Ok(());
    }
    let presentation_ids: Vec<i64> = targets.iter().map(|(_, p, _)| *p).collect();
    lock_presentations_ordered(&mut tx, &presentation_ids).await?;
    let version_ids: Vec<i64> = targets.iter().map(|(v, _, _)| *v).collect();
    let mut entity_ids: Vec<i64> = targets.iter().map(|(_, _, e)| *e).collect();
    entity_ids.sort_unstable();
    entity_ids.dedup();
    let descendant_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_entities WHERE series_id = ANY($1) AND type IN ('Season', 'Episode')",
    )
    .bind(&version_ids)
    .fetch_all(&mut *tx)
    .await?;
    let mut all_locked_entities = entity_ids.clone();
    all_locked_entities.extend(descendant_ids);
    all_locked_entities.sort_unstable();
    all_locked_entities.dedup();
    lock_entities_ordered(&mut tx, &all_locked_entities).await?;

    sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = ANY($1)")
        .bind(&entity_ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"UPDATE media_entities SET
               overview = NULL,
               tagline = NULL,
               community_rating = NULL,
               official_rating = NULL,
               provider_ids = '{}'::jsonb,
               tmdb_collection_id = NULL,
               tmdb_collection_name = NULL,
               people = '[]'::jsonb,
               genres = '[]'::jsonb,
               studios = '[]'::jsonb,
               tags = '[]'::jsonb,
               external_urls = '[]'::jsonb,
               remote_trailers = '[]'::jsonb,
               locked_fields = '[]'::jsonb,
               is_locked = FALSE,
               date_modified = NOW()
           WHERE id = ANY($1)"#,
    )
    .bind(&entity_ids)
    .execute(&mut *tx)
    .await?;
    sync_locked_entities_user_data_keys(
        &mut tx,
        &all_locked_entities,
        &KeySyncExtra::default(),
        KeySyncMode::Reidentify,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn set_item_public(pool: &PgPool, version_id: i64, is_public: bool) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity
           SET extra_data = jsonb_set(
                   CASE
                       WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                       THEN COALESCE(extra_data, '{}'::jsonb)
                       ELSE '{}'::jsonb
                   END,
                   '{IsPublic}',
                   to_jsonb($2::boolean),
                   true
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(is_public)
    .execute(pool)
    .await?;
    Ok(())
}

/// Run the edit against the current version row, under the same lock as probes.
pub async fn edit_media_streams<T>(
    pool: &PgPool,
    version_id: i64,
    edit: impl FnOnce(&mut Vec<JsonValue>) -> AppResult<T>,
) -> AppResult<T> {
    let mut tx = pool.begin().await?;
    let (mut sources, streams): (JsonValue, JsonValue) = sqlx::query_as(
        "SELECT media_sources, media_streams FROM media_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Item {version_id} not found")))?;
    let mut streams = match streams {
        JsonValue::Array(streams) => streams,
        _ => Vec::new(),
    };
    let result = edit(&mut streams)?;
    let streams = JsonValue::Array(streams);
    sync_source_streams(&mut sources, &streams);
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, media_streams = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(version_id)
    .bind(&sources)
    .bind(&streams)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result)
}

pub async fn add_entity_tags_for_version(
    pool: &PgPool,
    version_id: i64,
    new_tags: &[String],
) -> AppResult<()> {
    let trimmed: Vec<String> = new_tags
        .iter()
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
        .collect();
    if trimmed.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE media_entities entity SET
               tags = (
                   SELECT COALESCE(
                       jsonb_agg(deduped.display_tag ORDER BY deduped.source_priority, deduped.ord),
                       '[]'::jsonb
                   )
                   FROM (
                       SELECT DISTINCT ON (LOWER(BTRIM(raw.t)))
                              BTRIM(raw.t) AS display_tag,
                              raw.source_priority,
                              raw.ord
                         FROM (
                             SELECT existing.t, 0 AS source_priority, existing.ord
                               FROM jsonb_array_elements_text(
                                   CASE WHEN jsonb_typeof(entity.tags) = 'array' THEN entity.tags ELSE '[]'::jsonb END
                               ) WITH ORDINALITY AS existing(t, ord)
                             UNION ALL
                             SELECT incoming.t, 1 AS source_priority, incoming.ord
                               FROM UNNEST($2::text[]) WITH ORDINALITY AS incoming(t, ord)
                         ) raw
                        WHERE BTRIM(raw.t) <> ''
                        ORDER BY LOWER(BTRIM(raw.t)), raw.source_priority ASC, raw.ord ASC
                   ) deduped
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(&trimmed)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove_entity_tags_for_version(
    pool: &PgPool,
    version_id: i64,
    del_tags: &[String],
) -> AppResult<()> {
    let normalized: Vec<String> = del_tags
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    if normalized.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE media_entities entity SET
               tags = (
                   SELECT COALESCE(jsonb_agg(existing.t ORDER BY existing.ord), '[]'::jsonb)
                   FROM jsonb_array_elements_text(
                       CASE WHEN jsonb_typeof(entity.tags) = 'array' THEN entity.tags ELSE '[]'::jsonb END
                   ) WITH ORDINALITY AS existing(t, ord)
                   WHERE BTRIM(existing.t) <> ''
                     AND NOT (LOWER(BTRIM(existing.t)) = ANY($2::text[]))
               ),
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(&normalized)
    .execute(pool)
    .await?;
    Ok(())
}

// Parameter structs
// ============================================================

#[derive(Debug, Default)]
pub struct MediaItemInsert {
    pub name: String,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub item_type: String,
    pub parent_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub production_year: Option<i32>,
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub date_created: chrono::DateTime<chrono::Utc>,
    pub date_modified: Option<chrono::DateTime<chrono::Utc>>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub run_time_ticks: Option<i64>,
    pub is_folder: bool,
    /// Non-playable Series/Season container that still has an Emby item ID.
    pub is_synthetic: bool,
    pub path: Option<String>,
    /// Scanner-only package key for local movie folders. This is kept on the
    /// physical version and is never treated as a metadata-provider identity.
    pub source_group: Option<String>,
    pub library_id: i64,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub average_frame_rate: Option<f32>,
    pub container: Option<String>,
    pub size: Option<i64>,
    pub media_sources: JsonValue,
    pub media_streams: JsonValue,
    pub provider_ids: JsonValue,
    pub image_tags: JsonValue,
    pub backdrop_image_tags: JsonValue,
    pub people: JsonValue,
    pub genres: JsonValue,
    pub studios: JsonValue,
    pub tags: JsonValue,
    pub chapters: JsonValue,
    pub external_urls: JsonValue,
    pub remote_trailers: JsonValue,
    pub locked_fields: JsonValue,
    pub extra_data: JsonValue,
    pub is_locked: bool,
    pub tmdb_collection_id: Option<String>,
    pub tmdb_collection_name: Option<String>,
    pub strm_target: Option<String>,
}

impl MediaItemInsert {
    /// Initialize all JSON lists (including media sources and streams) as empty
    /// arrays and the provider and image maps as empty objects. Other fields
    /// retain their defaults, including JSON null for `extra_data`.
    pub fn empty_json_defaults() -> Self {
        Self {
            media_sources: serde_json::json!([]),
            media_streams: serde_json::json!([]),
            provider_ids: serde_json::json!({}),
            image_tags: serde_json::json!({}),
            backdrop_image_tags: serde_json::json!([]),
            people: serde_json::json!([]),
            genres: serde_json::json!([]),
            studios: serde_json::json!([]),
            tags: serde_json::json!([]),
            chapters: serde_json::json!([]),
            external_urls: serde_json::json!([]),
            remote_trailers: serde_json::json!([]),
            locked_fields: serde_json::json!([]),
            ..Self::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct MediaItemUpdate {
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub production_year: Option<i32>,
    pub clear_production_year: bool,
    pub community_rating: Option<f32>,
    pub clear_community_rating: bool,
    pub official_rating: Option<String>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub run_time_ticks: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub provider_ids: Option<JsonValue>,
    /// Manual edits replace the object. Provider refreshes merge by default.
    pub replace_provider_ids: bool,
    pub image_tags: Option<JsonValue>,
    pub backdrop_image_tags: Option<JsonValue>,
    pub people: Option<JsonValue>,
    pub genres: Option<JsonValue>,
    pub studios: Option<JsonValue>,
    pub tags: Option<JsonValue>,
    pub external_urls: Option<JsonValue>,
    pub remote_trailers: Option<JsonValue>,
    pub locked_fields: Option<JsonValue>,
    pub extra_data: Option<JsonValue>,
    pub is_locked: Option<bool>,
    pub tmdb_collection_id: Option<String>,
    pub tmdb_collection_name: Option<String>,
}

#[cfg(test)]
mod rename_and_subtitle_tests {
    use serde_json::json;

    use super::{reconcile_external_subtitle_streams, rewrite_directory_child_path};

    #[test]
    fn rewrite_directory_child_path_respects_directory_boundary() {
        assert_eq!(
            rewrite_directory_child_path(
                "/media/TV/ShowA/Season 01/S01E01.mkv",
                "/media/TV/ShowA",
                "/media/TV/ShowA (2020)"
            ),
            Some("/media/TV/ShowA (2020)/Season 01/S01E01.mkv".into())
        );
        assert_eq!(
            rewrite_directory_child_path("/media/TV/ShowA", "/media/TV/ShowA", "/media/TV/ShowB"),
            Some("/media/TV/ShowB".into())
        );
        assert_eq!(
            rewrite_directory_child_path(
                "/media/TV/ShowA2/S01E01.mkv",
                "/media/TV/ShowA",
                "/media/TV/ShowB"
            ),
            None
        );
    }

    #[test]
    fn scanner_owns_only_explicit_external_siblings_and_reserves_managed_indices() {
        let root = Some(std::path::Path::new("/data/subtitles"));
        let external = |path: &str, index: i64| json!({"Type": "Subtitle", "IsExternal": true, "Path": path, "Index": index});
        let mut tagged = external("/old-data/imported.srt", 4);
        tagged["LinlangManaged"] = json!(true);
        let kept = vec![
            json!({"Type": "Subtitle", "IsExternal": false, "Path": "/m/movie.mkv", "Index": 0}),
            external("/data/subtitles/42/legacy.srt", 1),
            tagged,
        ];
        assert!(reconcile_external_subtitle_streams(&kept, &[], root).is_none());

        let mut existing = kept.clone();
        existing.push(external("/m/movie.fr.srt", 4));
        let unchanged_paths = [external("/m/movie.fr.srt", 0)];
        let repaired =
            reconcile_external_subtitle_streams(&existing, &unchanged_paths, root).unwrap();
        assert!(repaired.starts_with(&kept));
        assert_eq!(repaired[3]["Index"], 5);

        existing.push(external("/data/subtitles-other/stale.srt", 5));
        let desired = vec![
            external("/m/movie.en.srt", 0),
            external("/m/movie.fr.srt", 1),
            external("/m/movie.en.srt", 2),
        ];
        let result = reconcile_external_subtitle_streams(&existing, &desired, root).unwrap();
        assert!(result.starts_with(&kept));
        assert_eq!(result.len(), 5);
        assert_eq!(result[3], external("/m/movie.en.srt", 5));
        assert_eq!(result[4], external("/m/movie.fr.srt", 6));
        assert!(reconcile_external_subtitle_streams(&result, &desired, root).is_none());
    }

    #[test]
    fn reconcile_external_subtitles_keeps_embedded_preserves_indices_and_drops_deleted() {
        let existing = vec![
            json!({"Index": 0, "Type": "Video", "Codec": "hevc"}),
            json!({"Index": 1, "Type": "Audio", "Codec": "aac"}),
            json!({"Index": 2, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 3, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.old.srt"}),
        ];

        // Identical external subtitles -> None (no DB write needed)
        let same = vec![
            json!({"Index": 0, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 1, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.old.srt"}),
        ];
        assert!(reconcile_external_subtitle_streams(&existing, &same, None).is_none());

        // Drop a.old.srt and add a.en.ass -> keeps embedded 0 & 1, preserves zh at 2, assigns 3 to en
        let next = vec![
            json!({"Index": 0, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.zh.srt"}),
            json!({"Index": 1, "Type": "Subtitle", "IsExternal": true, "Path": "/m/a.en.ass"}),
        ];
        let reconciled = reconcile_external_subtitle_streams(&existing, &next, None).unwrap();
        assert_eq!(reconciled.len(), 4);
        assert_eq!(reconciled[0]["Type"], "Video");
        assert_eq!(reconciled[1]["Type"], "Audio");
        assert_eq!(reconciled[2]["Path"], "/m/a.zh.srt");
        assert_eq!(reconciled[2]["Index"], 2);
        assert_eq!(reconciled[3]["Path"], "/m/a.en.ass");
        assert_eq!(reconciled[3]["Index"], 3);
    }

    #[test]
    fn merge_entity_extra_data_strips_managed_keys_and_handles_non_objects() {
        use super::merge_entity_extra_data;

        assert_eq!(
            merge_entity_extra_data(
                &json!({"ParsedName": "Show", "SeriesName": "Old", "SeasonName": "S1"}),
                Some(&json!({"SeriesName": "New"})),
                &["SeriesName", "SeasonName"],
            ),
            json!({"ParsedName": "Show", "SeriesName": "New"})
        );
        assert_eq!(
            merge_entity_extra_data(&json!(null), Some(&json!({"IsPublic": true})), &[]),
            json!({"IsPublic": true})
        );
    }
}
