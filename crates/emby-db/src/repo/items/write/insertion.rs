use super::*;

pub(super) fn parent_versions(row: &MediaItemInsert) -> Vec<i64> {
    [row.parent_id, row.series_id, row.season_id]
        .into_iter()
        .flatten()
        .collect()
}

pub(super) fn series_version(row: &MediaItemInsert) -> Option<i64> {
    match row.item_type.as_str() {
        "Season" | "Episode" => row.series_id,
        _ => None,
    }
}

/// Call after locking all referenced parent versions. The series cannot move
/// between reading its entity ID and taking the entity lock.
pub(super) async fn locked_series_providers(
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

pub(super) fn insert_keys(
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

pub(super) enum InsertMode<'a> {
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

pub(super) async fn insert_new_entity<'e, E>(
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
