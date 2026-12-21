//! Media entity/version insertion, metadata & media-info updates, and deletion.

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use super::versions::{
    canonical_entity_for_version, create_provisional_entity, lock_entities_ordered,
    lock_presentation_versions, lock_presentations_ordered, lock_source_group,
    lock_version_scope_advisory, move_presentation_to_entity,
};

pub async fn insert(pool: &PgPool, row: &MediaItemInsert) -> AppResult<Uuid> {
    let (entity_extra_data, version_extra_data) = split_extra_data(&row.extra_data);
    let source_group = row
        .source_group
        .as_deref()
        .map(str::trim)
        .filter(|group| !group.is_empty());
    if source_group.is_none() {
        return insert_without_source_group(pool, row, &entity_extra_data, &version_extra_data)
            .await;
    }

    let mut tx = pool.begin().await?;
    let source_group = source_group.expect("source group checked above");
    // A source package is the scanner's initial presentation boundary.
    // Metadata identity can later be shared with other presentations.
    lock_source_group(&mut tx, row.library_id, &row.item_type, source_group).await?;
    let existing_presentation = sqlx::query_as::<_, (Uuid, Uuid)>(
        r#"SELECT presentation.id, presentation.entity_id
                 FROM media_presentations presentation
                 JOIN media_entities entity ON entity.id = presentation.entity_id
                WHERE presentation.library_id = $1
                  AND presentation.source_group = $2
                  AND entity.type = $3
                ORDER BY presentation.id
                FOR UPDATE OF presentation"#,
    )
    .bind(row.library_id)
    .bind(source_group)
    .bind(&row.item_type)
    .fetch_optional(&mut *tx)
    .await?;
    let entity_id: Uuid = if let Some((_, entity_id)) = existing_presentation {
        // Lock the entity strictly AFTER presentation (Tier 2b -> 2c).
        lock_entities_ordered(&mut tx, &[entity_id]).await?;
        entity_id
    } else {
        sqlx::query_scalar(
            r#"INSERT INTO media_entities (
               name, original_title, sort_name, type, parent_id, series_id, season_id,
               index_number, parent_index_number, production_year, community_rating,
               official_rating, date_created, date_modified, premiere_date, end_date,
               is_folder, library_id, overview, tagline, provider_ids,
               image_tags, backdrop_image_tags,
               people, genres, studios, tags, external_urls, remote_trailers,
               locked_fields, extra_data
           ) VALUES (
               $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,
               $17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,
               $31
           ) RETURNING id"#,
        )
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
        .bind(&row.provider_ids)
        .bind(&row.image_tags)
        .bind(&row.backdrop_image_tags)
        .bind(&row.people)
        .bind(&row.genres)
        .bind(&row.studios)
        .bind(&row.tags)
        .bind(&row.external_urls)
        .bind(&row.remote_trailers)
        .bind(&row.locked_fields)
        .bind(entity_extra_data)
        .fetch_one(&mut *tx)
        .await?
    };

    let presentation_id: Uuid = if let Some((presentation_id, _)) = existing_presentation {
        presentation_id
    } else {
        sqlx::query_scalar(
            r#"INSERT INTO media_presentations (
                   entity_id, library_id, source_group, date_created, date_modified
               ) VALUES ($1, $2, $3, $4, $5)
               RETURNING id"#,
        )
        .bind(entity_id)
        .bind(row.library_id)
        .bind(source_group)
        .bind(row.date_created)
        .bind(row.date_modified)
        .fetch_one(&mut *tx)
        .await?
    };

    let version_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO media_versions (
               entity_id, presentation_id, library_id, path, is_synthetic, date_created, date_modified,
               run_time_ticks, video_codec, audio_codec, width, height,
               average_frame_rate, container, size, media_sources, media_streams,
               chapters, extra_data, source_group
           ) VALUES (
               $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20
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
    .bind(version_extra_data)
    .bind(source_group)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(version_id)
}

/// Insert an ungrouped version atomically in one database round trip.  This
/// is the dominant path for episodes and ordinary videos; grouped movie
/// imports retain their advisory-lock transaction in [`insert`].
async fn insert_without_source_group(
    pool: &PgPool,
    row: &MediaItemInsert,
    entity_extra_data: &JsonValue,
    version_extra_data: &JsonValue,
) -> AppResult<Uuid> {
    sqlx::query_scalar(
        r#"WITH entity AS (
               INSERT INTO media_entities (
                   name, original_title, sort_name, type, parent_id, series_id, season_id,
                   index_number, parent_index_number, production_year, community_rating,
                   official_rating, date_created, date_modified, premiere_date, end_date,
                   is_folder, library_id, overview, tagline, provider_ids,
                   image_tags, backdrop_image_tags, people, genres, studios, tags,
                   external_urls, remote_trailers, locked_fields, extra_data
               ) VALUES (
                   $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,
                   $17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31
               ) RETURNING id
           ), presentation AS (
               INSERT INTO media_presentations (
                   entity_id, library_id, source_group, date_created, date_modified
               ) SELECT id, $18, NULL, $13, $14 FROM entity
               RETURNING id
           ), version AS (
               INSERT INTO media_versions (
                   entity_id, presentation_id, library_id, path, is_synthetic, date_created,
                   date_modified, run_time_ticks, video_codec, audio_codec, width, height,
                   average_frame_rate, container, size, media_sources, media_streams, chapters,
                   extra_data, source_group
               ) SELECT entity.id, presentation.id, $18, $32, $33, $13, $14, $34, $35, $36,
                        $37, $38, $39, $40, $41, $42, $43, $44, $45, NULL
                 FROM entity CROSS JOIN presentation
               RETURNING id
           ) SELECT id FROM version"#,
    )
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
    .bind(&row.provider_ids)
    .bind(&row.image_tags)
    .bind(&row.backdrop_image_tags)
    .bind(&row.people)
    .bind(&row.genres)
    .bind(&row.studios)
    .bind(&row.tags)
    .bind(&row.external_urls)
    .bind(&row.remote_trailers)
    .bind(&row.locked_fields)
    .bind(entity_extra_data)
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
    .bind(version_extra_data)
    .fetch_one(pool)
    .await
    .map_err(AppError::DatabaseError)
}

pub(super) fn normalized_community_rating(value: Option<f32>) -> Option<f32> {
    value.filter(|value| value.is_finite() && (0.0..=10.0).contains(value))
}

fn split_extra_data(extra_data: &JsonValue) -> (JsonValue, JsonValue) {
    let mut entity_extra_data = extra_data.clone();
    let mut version_extra_data = serde_json::json!({});
    if let Some(object) = entity_extra_data.as_object_mut()
        && let Some(strm_target) = object.remove("StrmTarget")
    {
        version_extra_data["StrmTarget"] = strm_target;
    }
    (entity_extra_data, version_extra_data)
}

/// Persist metadata and return the version that remains addressable after
/// identity resolution. For normal files this is `id`; a duplicate synthetic
/// Series/Season is collapsed into the canonical hierarchy version.
pub async fn update_metadata(pool: &PgPool, id: Uuid, row: &MediaItemUpdate) -> AppResult<Uuid> {
    let community_rating = normalized_community_rating(row.community_rating);
    let mut transaction = pool.begin().await?;
    let canonical =
        canonical_entity_for_version(&mut transaction, id, row.provider_ids.as_ref()).await?;
    let entity_id = canonical.entity_id;
    let (entity_extra_data, _) = row
        .extra_data
        .as_ref()
        .map(split_extra_data)
        .unwrap_or_else(|| (serde_json::json!({}), serde_json::json!({})));
    sqlx::query(
        r#"UPDATE media_entities SET
               name = COALESCE($2, name),
               original_title = COALESCE($3, original_title),
               sort_name = COALESCE($4, sort_name),
               overview = COALESCE($5, overview),
               tagline = COALESCE($6, tagline),
               production_year = COALESCE($7, production_year),
               community_rating = COALESCE($8, community_rating),
               official_rating = COALESCE($9, official_rating),
               premiere_date = COALESCE($10, premiere_date),
               provider_ids = CASE
                   WHEN $11::jsonb IS NULL THEN provider_ids
                   ELSE COALESCE(provider_ids, '{}'::jsonb) || $11::jsonb
               END,
               image_tags = COALESCE($12, image_tags),
               backdrop_image_tags = COALESCE($13, backdrop_image_tags),
               people = COALESCE($14, people),
               genres = COALESCE($15, genres),
               studios = COALESCE($16, studios),
               tags = COALESCE($17, tags),
               end_date = COALESCE($18, end_date),
               extra_data = CASE
                   WHEN $19::jsonb IS NULL THEN extra_data
                   ELSE COALESCE(extra_data, '{}'::jsonb) || $19::jsonb
               END,
               index_number = COALESCE($20, index_number),
               parent_index_number = COALESCE($21, parent_index_number),
               external_urls = COALESCE($22, external_urls),
               remote_trailers = COALESCE($23, remote_trailers),
               locked_fields = COALESCE($24, locked_fields),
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
    .bind(&canonical.provider_ids)
    .bind(&row.image_tags)
    .bind(&row.backdrop_image_tags)
    .bind(&row.people)
    .bind(&row.genres)
    .bind(&row.studios)
    .bind(&row.tags)
    .bind(row.end_date)
    .bind(row.extra_data.as_ref().map(|_| &entity_extra_data))
    .bind(row.index_number)
    .bind(row.parent_index_number)
    .bind(&row.external_urls)
    .bind(&row.remote_trailers)
    .bind(&row.locked_fields)
    .execute(&mut *transaction)
    .await?;

    if let Some(run_time_ticks) = row.run_time_ticks {
        sqlx::query(
            "UPDATE media_versions SET run_time_ticks = $2, date_modified = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(run_time_ticks)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(canonical.version_id)
}

/// Clear a version presentation's scraped provider identity before an
/// intentional title-based re-identification.
///
/// Metadata entities may be shared by multiple physical presentations. In
/// that case detach only the current presentation first, so repairing one
/// scanner grouping cannot erase another directory's trusted identity.
pub async fn reset_provider_identity_for_version(pool: &PgPool, id: Uuid) -> AppResult<()> {
    let mut transaction = pool.begin().await?;
    // Tier 1: advisory locks before any row locks.
    let (presentation_id, _, _, _) = lock_version_scope_advisory(&mut transaction, id).await?;
    // Tier 2a -> 2b -> 2c: lock sibling versions, then presentation, then entity.
    let _ = lock_presentation_versions(&mut transaction, presentation_id).await?;
    lock_presentations_ordered(&mut transaction, &[presentation_id]).await?;
    let mut entity_id: Uuid =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *transaction)
            .await?;
    lock_entities_ordered(&mut transaction, &[entity_id]).await?;
    let (extra_data, production_year): (JsonValue, Option<i32>) =
        sqlx::query_as("SELECT extra_data, production_year FROM media_entities WHERE id = $1")
            .bind(entity_id)
            .fetch_one(&mut *transaction)
            .await?;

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
        move_presentation_to_entity(
            &mut transaction,
            presentation_id,
            entity_id,
            provisional_entity_id,
        )
        .await?;
        entity_id = provisional_entity_id;
    }

    sqlx::query("DELETE FROM media_entity_provider_ids WHERE entity_id = $1")
        .bind(entity_id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        r#"UPDATE media_entities
              SET provider_ids = '{}'::jsonb,
                  date_modified = NOW()
            WHERE id = $1"#,
    )
    .bind(entity_id)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn update_media_info(
    pool: &PgPool,
    id: Uuid,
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
    .bind(media_sources)
    .bind(media_streams)
    .bind(video_codec)
    .bind(audio_codec)
    .bind(width)
    .bind(height)
    .bind(average_frame_rate)
    .bind(container)
    .bind(size)
    .bind(run_time_ticks)
    .execute(pool)
    .await?;
    Ok(())
}

/// Replace chapter/marker information already extracted by another trusted
/// media server. This deliberately updates the physical version rather than
/// shared work metadata because chapter offsets may differ between versions.
pub async fn update_chapters(pool: &PgPool, id: Uuid, chapters: &JsonValue) -> AppResult<()> {
    sqlx::query("UPDATE media_versions SET chapters = $2, date_modified = NOW() WHERE id = $1")
        .bind(id)
        .bind(chapters)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_chapters_and_extra_data(
    pool: &PgPool,
    id: Uuid,
    chapters: &JsonValue,
    extra_data: &JsonValue,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_versions SET chapters = $2, extra_data = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(id)
    .bind(chapters)
    .bind(extra_data)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_strm_target(
    pool: &PgPool,
    id: Uuid,
    extra_data: &JsonValue,
    media_sources: &JsonValue,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_versions SET
               extra_data=$2, media_sources=$3, date_modified=NOW()
           WHERE id=$1"#,
    )
    .bind(id)
    .bind(extra_data)
    .bind(media_sources)
    .execute(pool)
    .await?;
    Ok(())
}

/// Update the scanner-derived display name without touching scraped metadata.
///
/// This is used when a pre-existing `.strm` filename was URL-escaped before
/// Linger learned to decode it during library discovery.
pub async fn update_scanned_display_name(pool: &PgPool, id: Uuid, name: &str) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity SET
               name = $2,
               sort_name = $3,
               date_modified = NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(id)
    .bind(name)
    .bind(name.to_lowercase())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_tv_episode_structure(
    pool: &PgPool,
    id: Uuid,
    parent_id: Uuid,
    series_id: Uuid,
    season_id: Uuid,
    index_number: Option<i32>,
    parent_index_number: Option<i32>,
    extra_data: &JsonValue,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity SET
               type='Episode',
               parent_id=$2,
               series_id=$3,
               season_id=$4,
               index_number=$5,
               parent_index_number=$6,
               extra_data=$7,
               date_modified=NOW()
           WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(id)
    .bind(parent_id)
    .bind(series_id)
    .bind(season_id)
    .bind(index_number)
    .bind(parent_index_number)
    .bind(extra_data)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Default)]
pub struct DeletedMediaCleanup {
    pub version_ids: Vec<Uuid>,
    pub public_ids: Vec<i64>,
    pub entity_ids: Vec<Uuid>,
    pub image_paths: Vec<String>,
}

pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<DeletedMediaCleanup> {
    delete_many(pool, &[id]).await
}

/// Remove a scanner reconciliation batch in one transaction.  Versions can
/// share an entity or a presentation, so cleanup remains conditional on there
/// being no surviving version.  Keeping all three deletion stages in the same
/// transaction avoids both per-file commits and transient orphan rows.
pub async fn delete_many(pool: &PgPool, ids: &[Uuid]) -> AppResult<DeletedMediaCleanup> {
    if ids.is_empty() {
        return Ok(DeletedMediaCleanup::default());
    }

    let mut transaction = pool.begin().await?;
    // Tier 2a -> 2b -> 2c: lock target versions, then presentations, then
    // entities in ascending id order so delete_many obeys the exact same total
    // order as insert, metadata updates, and provider resets.
    let targets: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        r#"SELECT id, presentation_id, entity_id FROM media_versions
           WHERE id = ANY($1)
           ORDER BY id
           FOR UPDATE"#,
    )
    .bind(ids)
    .fetch_all(&mut *transaction)
    .await?;
    if targets.is_empty() {
        transaction.commit().await?;
        return Ok(DeletedMediaCleanup::default());
    }
    let target_presentation_ids: Vec<Uuid> = targets
        .iter()
        .map(|(_, presentation_id, _)| *presentation_id)
        .collect();
    lock_presentations_ordered(&mut transaction, &target_presentation_ids).await?;
    let target_entity_ids: Vec<Uuid> = targets.iter().map(|(_, _, entity_id)| *entity_id).collect();
    lock_entities_ordered(&mut transaction, &target_entity_ids).await?;
    let deleted: Vec<(Uuid, Uuid, Uuid, i64)> = sqlx::query_as(
        r#"DELETE FROM media_versions WHERE id = ANY($1)
           RETURNING id, entity_id, presentation_id, public_id"#,
    )
    .bind(ids)
    .fetch_all(&mut *transaction)
    .await?;
    debug_assert!(!deleted.is_empty());

    let presentation_ids: Vec<Uuid> = deleted
        .iter()
        .map(|(_, _, presentation_id, _)| *presentation_id)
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
    .execute(&mut *transaction)
    .await?;

    let entity_ids: Vec<Uuid> = deleted
        .iter()
        .map(|(_, entity_id, _, _)| *entity_id)
        .collect();
    let removed_entities: Vec<Uuid> = sqlx::query_scalar(
        r#"DELETE FROM media_entities entity
           WHERE entity.id = ANY($1)
             AND NOT EXISTS (
                 SELECT 1 FROM media_versions version WHERE version.entity_id = entity.id
             )
           RETURNING entity.id"#,
    )
    .bind(&entity_ids)
    .fetch_all(&mut *transaction)
    .await?;
    let deleted_image_paths: Vec<String> = if removed_entities.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = ANY($1) RETURNING path",
        )
        .bind(&removed_entities)
        .fetch_all(&mut *transaction)
        .await?
    };
    // Imported artwork is content-addressed and can be shared by multiple
    // entities (or a person record). Delete only files with no surviving DB
    // reference after this batch.
    let unreferenced_image_paths = if deleted_image_paths.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar(
            r#"SELECT DISTINCT candidate.path
               FROM UNNEST($1::text[]) AS candidate(path)
               WHERE NULLIF(candidate.path, '') IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM images image WHERE image.path = candidate.path)
                 AND NOT EXISTS (
                     SELECT 1 FROM people person
                      WHERE person.image_path = candidate.path
                        AND person.image_path IS NOT NULL
                        AND person.image_path <> ''
                 )"#,
        )
        .bind(&deleted_image_paths)
        .fetch_all(&mut *transaction)
        .await?
    };

    transaction.commit().await?;
    Ok(DeletedMediaCleanup {
        version_ids: deleted.iter().map(|(id, _, _, _)| *id).collect(),
        public_ids: deleted
            .iter()
            .map(|(_, _, _, public_id)| *public_id)
            .collect(),
        entity_ids: removed_entities,
        image_paths: unreferenced_image_paths,
    })
}

pub async fn delete_by_library(pool: &PgPool, library_id: Uuid) -> AppResult<()> {
    sqlx::query("DELETE FROM media_entities WHERE library_id = $1")
        .bind(library_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_media_sources(
    pool: &PgPool,
    id: Uuid,
    media_sources: &JsonValue,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, date_modified = NOW() WHERE id = $1",
    )
    .bind(id)
    .bind(media_sources)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clear replaceable metadata and/or stored artwork for one entity prior to a
/// forced metadata refresh, returning any deleted artwork paths for cleanup.
pub async fn prepare_metadata_refresh_reset(
    pool: &PgPool,
    item_id: Uuid,
    replace_metadata: bool,
    replace_images: bool,
) -> AppResult<Vec<String>> {
    if !replace_metadata && !replace_images {
        return Ok(Vec::new());
    }
    let mut transaction = pool.begin().await?;
    let mut replaced_image_paths = Vec::new();
    if replace_metadata {
        sqlx::query(
            "UPDATE media_entities SET overview=NULL, genres='[]', people='[]', studios='[]' WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(item_id)
        .execute(&mut *transaction)
        .await?;
    }
    if replace_images {
        replaced_image_paths = sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = (SELECT entity_id FROM media_versions WHERE id = $1) RETURNING path",
        )
        .bind(item_id)
        .fetch_all(&mut *transaction)
        .await?;
        sqlx::query(
            "UPDATE media_entities SET image_tags='{}', backdrop_image_tags='[]' WHERE id = (SELECT entity_id FROM media_versions WHERE id = $1)",
        )
        .bind(item_id)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(replaced_image_paths)
}

/// Reset scraped metadata columns across all entities referenced by `item_ids`.
pub async fn reset_metadata_fields_for_versions(pool: &PgPool, item_ids: &[Uuid]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE media_entities entity SET
               overview = NULL,
               tagline = NULL,
               community_rating = NULL,
               official_rating = NULL,
               provider_ids = '{}'::jsonb,
               people = '[]'::jsonb,
               genres = '[]'::jsonb,
               studios = '[]'::jsonb,
               tags = '[]'::jsonb,
               external_urls = '[]'::jsonb,
               remote_trailers = '[]'::jsonb,
               locked_fields = '[]'::jsonb,
               date_modified = NOW()
           WHERE entity.id IN (SELECT entity_id FROM media_versions WHERE id = ANY($1))"#,
    )
    .bind(item_ids)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_item_public(pool: &PgPool, version_id: Uuid, is_public: bool) -> AppResult<()> {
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

pub async fn update_media_sources_and_streams(
    pool: &PgPool,
    version_id: Uuid,
    media_sources: &JsonValue,
    media_streams: &JsonValue,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_versions SET media_sources = $2, media_streams = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(version_id)
    .bind(media_sources)
    .bind(media_streams)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn add_entity_tags_for_version(
    pool: &PgPool,
    version_id: Uuid,
    new_tags: &[String],
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity SET tags = (
            SELECT jsonb_agg(DISTINCT t) FROM (
                SELECT jsonb_array_elements_text(tags) as t
                UNION
                SELECT unnest($2::text[]) as t
            ) sub
        ) WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(new_tags)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remove_entity_tags_for_version(
    pool: &PgPool,
    version_id: Uuid,
    del_tags: &[String],
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE media_entities entity SET tags = (
            SELECT COALESCE(jsonb_agg(t), '[]'::jsonb)
            FROM jsonb_array_elements_text(tags) t
            WHERE t != ALL($2::text[])
        ) WHERE entity.id = (SELECT entity_id FROM media_versions WHERE id = $1)"#,
    )
    .bind(version_id)
    .bind(del_tags)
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
    pub parent_id: Option<Uuid>,
    pub series_id: Option<Uuid>,
    pub season_id: Option<Uuid>,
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
    pub library_id: Uuid,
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
}

#[derive(Debug, Default)]
pub struct MediaItemUpdate {
    pub name: Option<String>,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub production_year: Option<i32>,
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub premiere_date: Option<chrono::DateTime<chrono::Utc>>,
    pub end_date: Option<chrono::DateTime<chrono::Utc>>,
    pub run_time_ticks: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub provider_ids: Option<JsonValue>,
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
}
