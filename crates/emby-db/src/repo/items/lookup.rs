//! Direct item lookups, ancestor traversal, version-group reads, and scanner lookups.

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use super::{MEDIA_ITEM_FROM, SELECT_COLS};
use crate::models::MediaItemRow;

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<MediaItemRow>> {
    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_public_id(pool: &PgPool, public_id: i64) -> AppResult<Option<MediaItemRow>> {
    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.public_id = $1"
    ))
    .bind(public_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_public_ids(pool: &PgPool, public_ids: &[i64]) -> AppResult<Vec<MediaItemRow>> {
    if public_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.public_id = ANY($1)"
    ))
    .bind(public_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_by_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<MediaItemRow>> {
    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.id = ANY($1)"
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Returns an item's parent chain from its immediate parent towards the root.
/// The recursive query preserves the API's bounded traversal semantics without
/// turning a deep breadcrumb request into one database round trip per level.
pub async fn get_ancestors(pool: &PgPool, id: Uuid) -> AppResult<Vec<MediaItemRow>> {
    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        r#"
        WITH RECURSIVE ancestor_ids(id, depth) AS (
            SELECT child.parent_id, 1
            FROM {MEDIA_ITEM_FROM}
            WHERE version.id = $1
              AND child.parent_id IS NOT NULL

            UNION ALL

            SELECT parent.parent_id, ancestor_ids.depth + 1
            FROM ancestor_ids
            JOIN media_versions parent_version ON parent_version.id = ancestor_ids.id
            JOIN media_entities parent ON parent.id = parent_version.entity_id
            WHERE parent.parent_id IS NOT NULL
              AND ancestor_ids.depth < 100
        )
        SELECT {SELECT_COLS}
        FROM ancestor_ids
        JOIN media_versions version ON version.id = ancestor_ids.id
        JOIN media_entities media_items ON media_items.id = version.entity_id
        ORDER BY ancestor_ids.depth ASC
        "#,
        MEDIA_ITEM_FROM = MEDIA_ITEM_FROM.replace("media_items", "child"),
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Fetch every physical version for the specified canonical entities. Movie
/// and episode playback groups both use this canonical boundary.
pub async fn get_by_entity_ids(pool: &PgPool, entity_ids: &[Uuid]) -> AppResult<Vec<MediaItemRow>> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} \
         WHERE media_items.id = ANY($1) \
         ORDER BY media_items.id, version.public_id"
    ))
    .bind(entity_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Fetch every physical version in the requested local presentation groups.
/// A presentation can share canonical metadata with another directory while
/// remaining a separate item in library browse results.
pub async fn get_by_presentation_ids(
    pool: &PgPool,
    presentation_ids: &[Uuid],
) -> AppResult<Vec<MediaItemRow>> {
    if presentation_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE version.presentation_id = ANY($1)
         ORDER BY version.presentation_id, version.public_id"
    ))
    .bind(presentation_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Resolve a media source back to the physical version that owns it. Primary
/// sources use the public `mediasource_<version public id>` convention; the
/// JSON lookup preserves support for explicitly stored alternate source IDs.
pub async fn get_by_entity_media_source_id(
    pool: &PgPool,
    entity_id: Uuid,
    media_source_id: &str,
) -> AppResult<Option<MediaItemRow>> {
    if let Some(public_id) = media_source_id
        .strip_prefix("mediasource_")
        .and_then(|value| value.parse::<i64>().ok())
    {
        let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
            "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} \
             WHERE media_items.id = $1 AND version.public_id = $2"
        ))
        .bind(entity_id)
        .bind(public_id)
        .fetch_optional(pool)
        .await?;
        return Ok(row);
    }

    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} \
         WHERE media_items.id = $1 AND EXISTS (\
             SELECT 1\
             FROM jsonb_array_elements(\
                 CASE WHEN jsonb_typeof(COALESCE(version.media_sources, '[]'::jsonb)) = 'array'\
                      THEN COALESCE(version.media_sources, '[]'::jsonb)\
                      ELSE '[]'::jsonb\
                 END\
             ) AS source\
             WHERE source->>'Id' = $2\
         )\
         LIMIT 1"
    ))
    .bind(entity_id)
    .bind(media_source_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Resolve a media source to its physical version within one presentation.
/// This prevents a shared metadata entity from exposing a file in another
/// directory group through a source ID.
pub async fn get_by_presentation_media_source_id(
    pool: &PgPool,
    presentation_id: Uuid,
    media_source_id: &str,
) -> AppResult<Option<MediaItemRow>> {
    if let Some(public_id) = media_source_id
        .strip_prefix("mediasource_")
        .and_then(|value| value.parse::<i64>().ok())
    {
        let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
            "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
             WHERE version.presentation_id = $1 AND version.public_id = $2"
        ))
        .bind(presentation_id)
        .bind(public_id)
        .fetch_optional(pool)
        .await?;
        return Ok(row);
    }

    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE version.presentation_id = $1 AND EXISTS (
             SELECT 1
             FROM jsonb_array_elements(
                 CASE WHEN jsonb_typeof(COALESCE(version.media_sources, '[]'::jsonb)) = 'array'
                      THEN COALESCE(version.media_sources, '[]'::jsonb)
                      ELSE '[]'::jsonb
                 END
             ) AS source
             WHERE source->>'Id' = $2
         )
         LIMIT 1"
    ))
    .bind(presentation_id)
    .bind(media_source_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_path(pool: &PgPool, path: &str) -> AppResult<Option<MediaItemRow>> {
    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.path = $1"
    ))
    .bind(path)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Resolve many physical paths without materializing the full media row for
/// each match. Used by collection imports where only membership IDs are
/// needed.
pub async fn version_ids_by_paths(
    pool: &PgPool,
    paths: &[String],
) -> AppResult<HashMap<String, Uuid>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (String, Uuid)>(
        r#"SELECT DISTINCT ON (path) path, id
             FROM media_versions
            WHERE path = ANY($1)
            ORDER BY path, date_modified DESC, id"#,
    )
    .bind(paths)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Resolve trusted movie provider identities to one playable version. Path
/// and source-item matches should be preferred by callers because the same
/// work may legitimately exist in multiple libraries.
pub async fn movie_version_ids_by_provider(
    pool: &PgPool,
    identities: &[(String, String)],
) -> AppResult<HashMap<(String, String), Uuid>> {
    if identities.is_empty() {
        return Ok(HashMap::new());
    }
    let providers: Vec<String> = identities.iter().map(|value| value.0.clone()).collect();
    let external_ids: Vec<String> = identities.iter().map(|value| value.1.clone()).collect();
    let rows = sqlx::query_as::<_, (String, String, Uuid)>(
        r#"SELECT DISTINCT ON (identity.provider, identity.external_id)
                  identity.provider, identity.external_id, version.id
             FROM UNNEST($1::text[], $2::text[]) AS identity(provider, external_id)
             JOIN media_entity_provider_ids provider_id
               ON provider_id.provider = identity.provider
              AND provider_id.external_id = identity.external_id
              AND provider_id.media_type = 'Movie'
             JOIN media_versions version ON version.entity_id = provider_id.entity_id
            ORDER BY identity.provider, identity.external_id,
                     version.date_modified DESC, version.id"#,
    )
    .bind(&providers)
    .bind(&external_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(provider, external_id, id)| ((provider, external_id), id))
        .collect())
}

pub async fn get_by_strm_target(pool: &PgPool, target: &str) -> AppResult<Option<MediaItemRow>> {
    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.extra_data->>'StrmTarget' = $1 LIMIT 1"
    ))
    .bind(target)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_path_in_library(
    pool: &PgPool,
    library_id: Uuid,
    path: &str,
) -> AppResult<Option<MediaItemRow>> {
    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} WHERE version.library_id = $1 AND version.path = $2"
    ))
    .bind(library_id)
    .bind(path)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

#[derive(Debug, sqlx::FromRow)]
pub struct ScannerMediaItemRow {
    pub id: Uuid,
    pub name: String,
    pub r#type: String,
    pub series_id: Option<Uuid>,
    pub production_year: Option<i32>,
    pub path: String,
    pub provider_ids: JsonValue,
    pub image_tags: JsonValue,
    pub media_sources: JsonValue,
    pub media_streams: JsonValue,
    pub extra_data: JsonValue,
}

/// Compact batch projection for full-library reconciliation. Scanner decisions
/// do not need people, genres, chapters, artwork arrays, or public parent
/// lookups from the API projection.
pub async fn get_scanner_items_by_paths(
    pool: &PgPool,
    library_id: Uuid,
    paths: &[String],
) -> AppResult<Vec<ScannerMediaItemRow>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"SELECT version.id, entity.name, entity.type AS "type", entity.series_id,
                  entity.production_year, version.path,
                  entity.provider_ids, entity.image_tags,
                  version.media_sources, version.media_streams,
                  COALESCE(entity.extra_data, '{}'::jsonb) ||
                      COALESCE(version.extra_data, '{}'::jsonb) AS extra_data
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.library_id = $1 AND version.path = ANY($2)"#,
    )
    .bind(library_id)
    .bind(paths)
    .fetch_all(pool)
    .await?)
}

/// Resolve the canonical entity currently attached to an externally
/// addressable version item.
pub async fn entity_id_for_version(pool: &PgPool, version_id: Uuid) -> AppResult<Option<Uuid>> {
    sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
        .bind(version_id)
        .fetch_optional(pool)
        .await
        .map_err(AppError::DatabaseError)
}

/// Filter a batch of candidate version UUIDs down to the ones that currently
/// exist in `media_versions`.
pub async fn existing_version_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<Uuid>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_scalar::<_, Uuid>("SELECT id FROM media_versions WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Read the `provider_ids` JSON object for the entity backing a version.
pub async fn get_provider_ids_for_version(
    pool: &PgPool,
    version_id: Uuid,
) -> AppResult<Option<JsonValue>> {
    let row = sqlx::query_scalar::<_, JsonValue>(
        r#"SELECT entity.provider_ids
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1"#,
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Resolve one representative version ID per entity in a recursive metadata
/// refresh scope (`Series` -> Series/Seasons/Episodes; `Season` -> Season/Episodes).
pub async fn get_recursive_refresh_version_ids(
    pool: &PgPool,
    item_id: Uuid,
    item_type: &str,
) -> AppResult<Vec<Uuid>> {
    let sql = match item_type {
        "Series" => {
            r#"WITH target_versions AS (
                   SELECT DISTINCT ON (version.entity_id)
                          version.id, entity.type, entity.parent_index_number,
                          entity.index_number, entity.sort_name, entity.name
                     FROM media_versions version
                     JOIN media_entities entity ON entity.id = version.entity_id
                    WHERE version.id = $1 OR entity.parent_id = $1 OR entity.series_id = $1
                    ORDER BY version.entity_id,
                             CASE WHEN version.id = $1 THEN 0 ELSE 1 END,
                             version.public_id
               )
               SELECT id FROM target_versions
               ORDER BY CASE type WHEN 'Series' THEN 0 WHEN 'Season' THEN 1 WHEN 'Episode' THEN 2 ELSE 3 END,
                        parent_index_number NULLS FIRST,
                        index_number NULLS FIRST,
                        sort_name NULLS LAST,
                        name"#
        }
        "Season" => {
            r#"WITH target_versions AS (
                   SELECT DISTINCT ON (version.entity_id)
                          version.id, entity.type, entity.parent_index_number,
                          entity.index_number, entity.sort_name, entity.name
                     FROM media_versions version
                     JOIN media_entities entity ON entity.id = version.entity_id
                    WHERE version.id = $1 OR entity.parent_id = $1 OR entity.season_id = $1
                    ORDER BY version.entity_id,
                             CASE WHEN version.id = $1 THEN 0 ELSE 1 END,
                             version.public_id
               )
               SELECT id FROM target_versions
               ORDER BY CASE type WHEN 'Season' THEN 0 WHEN 'Episode' THEN 1 ELSE 2 END,
                        parent_index_number NULLS FIRST,
                        index_number NULLS FIRST,
                        sort_name NULLS LAST,
                        name"#
        }
        _ => return Ok(vec![item_id]),
    };
    let ids = sqlx::query_scalar::<_, Uuid>(sql)
        .bind(item_id)
        .fetch_all(pool)
        .await?;
    Ok(ids)
}

/// List episodes that have detected intro markers (`IntroEndTicks > IntroStartTicks`).
pub async fn list_episode_intros(pool: &PgPool) -> AppResult<Vec<(i64, String, i64, i64)>> {
    let rows: Vec<(i64, String, i64, i64)> = sqlx::query_as(
        r#"WITH episode_markers AS (
               SELECT version.public_id,
                      COALESCE(version.path, '') AS path,
                      COALESCE(
                          (SELECT MIN((ch.value->>'StartPositionTicks')::bigint)
                             FROM jsonb_array_elements(
                                      CASE WHEN jsonb_typeof(version.chapters) = 'array'
                                           THEN version.chapters ELSE '[]'::jsonb END
                                  ) AS ch(value)
                            WHERE ch.value->>'MarkerType' = 'IntroStart'
                              AND NULLIF(BTRIM(ch.value->>'StartPositionTicks'), '') ~ '^[0-9]+$'),
                          (version.extra_data->>'IntroStartTicks')::bigint,
                          0
                      ) AS intro_start,
                      COALESCE(
                          (SELECT MIN((ch.value->>'StartPositionTicks')::bigint)
                             FROM jsonb_array_elements(
                                      CASE WHEN jsonb_typeof(version.chapters) = 'array'
                                           THEN version.chapters ELSE '[]'::jsonb END
                                  ) AS ch(value)
                            WHERE ch.value->>'MarkerType' = 'IntroEnd'
                              AND NULLIF(BTRIM(ch.value->>'StartPositionTicks'), '') ~ '^[0-9]+$'),
                          (version.extra_data->>'IntroEndTicks')::bigint,
                          0
                      ) AS intro_end
               FROM media_versions version
               JOIN media_entities entity ON entity.id = version.entity_id
               WHERE entity.type = 'Episode'
           )
           SELECT public_id, path, intro_start, intro_end
           FROM episode_markers
           WHERE intro_end > intro_start
           ORDER BY path, public_id"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Collect distinct non-null filesystem paths for a folder item and all descendants.
pub async fn get_item_tree_paths(pool: &PgPool, item_id: Uuid) -> AppResult<Vec<String>> {
    let paths: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT version.path FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.path IS NOT NULL
             AND (version.id = $1 OR entity.parent_id = $1 OR entity.series_id = $1 OR entity.season_id = $1)
           ORDER BY version.path"#,
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(paths)
}

/// Collect all version IDs belonging to a folder item and all its descendants.
pub async fn get_item_tree_ids(pool: &PgPool, item_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT version.id FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE version.id = $1 OR entity.parent_id = $1 OR entity.series_id = $1 OR entity.season_id = $1
           ORDER BY version.id"#,
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Ordered episode version IDs grouped by `series_id`.
pub async fn get_episode_ids_by_series(
    pool: &PgPool,
    series_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Vec<Uuid>>> {
    if series_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Vec<Uuid>)>(
        r#"SELECT entity.series_id, ARRAY_AGG(version.id ORDER BY
                    entity.parent_index_number NULLS LAST,
                    entity.index_number NULLS LAST,
                    entity.sort_name NULLS LAST,
                    entity.name)
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
          WHERE entity.type = 'Episode' AND entity.series_id = ANY($1)
          GROUP BY entity.series_id"#,
    )
    .bind(series_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Ordered episode version IDs grouped by `season_id`.
pub async fn get_episode_ids_by_seasons(
    pool: &PgPool,
    season_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Vec<Uuid>>> {
    if season_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Vec<Uuid>)>(
        r#"SELECT entity.season_id, ARRAY_AGG(version.id ORDER BY
                    entity.index_number NULLS LAST,
                    entity.sort_name NULLS LAST,
                    entity.name)
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
          WHERE entity.type = 'Episode' AND entity.season_id = ANY($1)
          GROUP BY entity.season_id"#,
    )
    .bind(season_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Find non-folder items of the same type sharing at least one genre with `item_id`,
/// ordered by community rating and creation date.
pub async fn get_similar_items(
    pool: &PgPool,
    item_id: Uuid,
    item_type: &str,
    visible_libraries: &[Uuid],
    rating_limit: Option<i32>,
    limit: i64,
) -> AppResult<Vec<MediaItemRow>> {
    if visible_libraries.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let rating_expression = super::inherited_parental_rating_value_sql("media_items");
    let similar_sql = format!(
        r#"SELECT * FROM (
               SELECT DISTINCT ON (CASE WHEN media_items.type = 'Movie' THEN media_items.id ELSE version.id END)
                      {SELECT_COLS}
                 FROM media_versions version
                 JOIN media_entities media_items ON media_items.id = version.entity_id
                WHERE version.id != $1
                  AND (media_items.type <> 'Movie' OR media_items.id <> (
                      SELECT entity_id FROM media_versions WHERE id = $1
                  ))
                  AND media_items.type = $2
                  AND media_items.library_id = ANY($4)
                  AND (media_items.type = 'Series' OR media_items.is_folder = FALSE)
                  AND media_items.genres ?| (SELECT array_agg(g) FROM jsonb_array_elements_text(
                      (SELECT entity.genres FROM media_versions selected JOIN media_entities entity ON entity.id = selected.entity_id WHERE selected.id = $1)
                  ) g)
                  AND ($5::INTEGER IS NULL OR ($5::INTEGER >= 0 AND ({rating_expression}) <= $5))
                ORDER BY CASE WHEN media_items.type = 'Movie' THEN media_items.id ELSE version.id END,
                         media_items.community_rating DESC NULLS LAST,
                         media_items.date_created DESC,
                         version.public_id ASC
           ) AS ranked_items
           ORDER BY ranked_items.community_rating DESC NULLS LAST, ranked_items.date_created DESC
           LIMIT $3"#,
    );
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(similar_sql))
        .bind(item_id)
        .bind(item_type)
        .bind(limit)
        .bind(visible_libraries)
        .bind(rating_limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Count non-synthetic physical media versions in a library (used by mount-anomaly guard).
pub async fn count_library_physical_versions(pool: &PgPool, library_id: Uuid) -> AppResult<usize> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_versions WHERE library_id = $1 AND path IS NOT NULL AND is_synthetic = FALSE",
    )
    .bind(library_id)
    .fetch_one(pool)
    .await?;
    Ok(usize::try_from(count.max(0)).unwrap_or(usize::MAX))
}

/// Keyset-paginated read of `(id, public_id, path)` for non-synthetic physical
/// versions in a library, bounding reconciliation memory on 150k+ libraries.
pub async fn list_library_physical_paths_after(
    pool: &PgPool,
    library_id: Uuid,
    after_id: Option<Uuid>,
    limit: i64,
) -> AppResult<Vec<(Uuid, i64, String)>> {
    let rows = sqlx::query_as::<_, (Uuid, i64, String)>(
        r#"SELECT id, public_id, path
           FROM media_versions
           WHERE library_id = $1
             AND path IS NOT NULL
             AND is_synthetic = FALSE
             AND ($2::uuid IS NULL OR id > $2)
           ORDER BY id ASC
           LIMIT $3"#,
    )
    .bind(library_id)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Look up an existing scanner-owned synthetic `Series` container by parsed/display name and optional year.
pub async fn find_synthetic_series_by_name_and_year(
    pool: &PgPool,
    library_id: Uuid,
    name: &str,
    year: Option<i32>,
) -> AppResult<Option<MediaItemRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE media_items.library_id = $1
           AND media_items.type = 'Series'
           AND version.is_synthetic = TRUE
           AND (lower(media_items.name) = lower($2) OR lower(media_items.extra_data->>'ParsedName') = lower($2))
           AND ($3::INTEGER IS NULL
                OR media_items.production_year = $3
                OR media_items.extra_data->>'ParsedYear' = $3::TEXT)
         LIMIT 1"
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(name)
        .bind(year)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Look up an existing scanner-owned synthetic `Season` container by series and season number.
pub async fn find_synthetic_season_by_number(
    pool: &PgPool,
    library_id: Uuid,
    series_id: Uuid,
    season_number: i32,
) -> AppResult<Option<MediaItemRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE media_items.library_id = $1
           AND media_items.type = 'Season'
           AND media_items.series_id = $2
           AND media_items.index_number = $3
           AND version.is_synthetic = TRUE
         LIMIT 1"
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(series_id)
        .bind(season_number)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[derive(Debug, sqlx::FromRow)]
pub struct MarkerSeriesRow {
    pub id: Uuid,
    pub name: String,
    pub provider_ids: JsonValue,
}

#[derive(Debug, sqlx::FromRow)]
pub struct MarkerEpisodeRow {
    pub id: Uuid,
    pub public_id: i64,
    pub path: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
    pub extra_data: JsonValue,
}

pub async fn list_marker_series(
    pool: &PgPool,
    library_ids: &[Uuid],
) -> AppResult<Vec<MarkerSeriesRow>> {
    if library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, MarkerSeriesRow>(
        r#"SELECT version.id, entity.name, entity.provider_ids
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = ANY($1)
             AND entity.type = 'Series'
             AND version.is_synthetic = TRUE
           ORDER BY entity.library_id, entity.sort_name, version.id"#,
    )
    .bind(library_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_marker_episodes(
    pool: &PgPool,
    series_id: Uuid,
) -> AppResult<Vec<MarkerEpisodeRow>> {
    let rows = sqlx::query_as::<_, MarkerEpisodeRow>(
        r#"SELECT version.id, version.public_id, version.path, version.run_time_ticks,
                  entity.parent_index_number, entity.index_number,
                  COALESCE(entity.extra_data, '{}'::jsonb) ||
                      COALESCE(version.extra_data, '{}'::jsonb) AS extra_data
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.type = 'Episode' AND entity.series_id = $1
           ORDER BY entity.parent_index_number NULLS LAST,
                    entity.index_number NULLS LAST, version.id"#,
    )
    .bind(series_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_orphaned_synthetic_seasons(
    pool: &PgPool,
    library_id: Uuid,
) -> AppResult<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        r#"SELECT version.id
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND entity.type = 'Season'
             AND version.is_synthetic = TRUE
             AND NOT EXISTS (
                 SELECT 1
                 FROM media_entities child
                 WHERE child.library_id = $1
                   AND (child.parent_id = version.id OR child.season_id = version.id)
             )
           ORDER BY version.id"#,
    )
    .bind(library_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

pub async fn list_orphaned_synthetic_series(
    pool: &PgPool,
    library_id: Uuid,
) -> AppResult<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        r#"SELECT version.id
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND entity.type = 'Series'
             AND version.is_synthetic = TRUE
             AND NOT EXISTS (
                 SELECT 1
                 FROM media_entities child
                 WHERE child.library_id = $1
                   AND (child.parent_id = version.id OR child.series_id = version.id)
             )
           ORDER BY version.id"#,
    )
    .bind(library_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}
