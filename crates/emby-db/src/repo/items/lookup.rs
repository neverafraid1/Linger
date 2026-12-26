//! Direct item lookups, ancestor traversal, version-group reads, and scanner lookups.

use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;

use super::{MEDIA_ITEM_FROM, SELECT_COLS, select_cols_for};
use crate::models::MediaItemRow;

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<MediaItemRow>> {
    get_by_id_projected(pool, id, false).await
}

pub async fn get_by_id_projected(
    pool: &PgPool,
    id: i64,
    lite: bool,
) -> AppResult<Option<MediaItemRow>> {
    let cols = select_cols_for(lite);
    let sql = format!("SELECT {cols} FROM {MEDIA_ITEM_FROM} WHERE version.id = $1");
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn entity_ids_for_versions(pool: &PgPool, ids: &[i64]) -> AppResult<HashMap<i64, i64>> {
    let rows = sqlx::query_as::<_, (i64, i64)>(
        "SELECT id, entity_id FROM media_versions WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

#[derive(sqlx::FromRow)]
pub struct CoverCandidate {
    pub id: i64,
    pub entity_id: i64,
    pub community_rating: Option<f32>,
    pub date_created: chrono::DateTime<chrono::Utc>,
    pub image_tags: JsonValue,
    pub backdrop_image_tags: JsonValue,
}

pub async fn cover_candidates(pool: &PgPool, ids: &[i64]) -> AppResult<Vec<CoverCandidate>> {
    Ok(sqlx::query_as::<_, CoverCandidate>(trusted_sql!(
        "SELECT version.id, version.entity_id, media_items.community_rating, media_items.date_created,
            media_items.image_tags, media_items.backdrop_image_tags
         FROM {MEDIA_ITEM_FROM} WHERE version.id = ANY($1)"
    )).bind(ids).fetch_all(pool).await?)
}

pub async fn get_by_ids(pool: &PgPool, ids: &[i64]) -> AppResult<Vec<MediaItemRow>> {
    get_by_ids_projected(pool, ids, false).await
}

pub async fn get_by_ids_projected(
    pool: &PgPool,
    ids: &[i64],
    lite: bool,
) -> AppResult<Vec<MediaItemRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let cols = select_cols_for(lite);
    let sql = format!("SELECT {cols} FROM {MEDIA_ITEM_FROM} WHERE version.id = ANY($1)");
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Returns an item's parent chain from its immediate parent towards the root.
/// The recursive query preserves the API's bounded traversal semantics without
/// turning a deep breadcrumb request into one database round trip per level.
pub async fn get_ancestors(pool: &PgPool, id: i64) -> AppResult<Vec<MediaItemRow>> {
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
pub async fn get_by_entity_ids(pool: &PgPool, entity_ids: &[i64]) -> AppResult<Vec<MediaItemRow>> {
    if entity_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM} \
         WHERE media_items.id = ANY($1) \
         ORDER BY media_items.id, version.id"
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
    presentation_ids: &[i64],
) -> AppResult<Vec<MediaItemRow>> {
    if presentation_ids.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE version.presentation_id = ANY($1)
         ORDER BY version.presentation_id, version.id"
    ))
    .bind(presentation_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Resolve a media source back to the physical version that owns it. Primary
/// sources use the `mediasource_<version id>` convention; the JSON lookup
/// preserves support for explicitly stored alternate source IDs.
pub async fn get_by_entity_media_source_id(
    pool: &PgPool,
    entity_id: i64,
    media_source_id: &str,
) -> AppResult<Option<MediaItemRow>> {
    if let Some(version_id) = media_source_id
        .strip_prefix("mediasource_")
        .and_then(|value| value.parse::<i64>().ok())
    {
        let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
            r#"SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
               WHERE media_items.id = $1 AND version.id = $2"#
        ))
        .bind(entity_id)
        .bind(version_id)
        .fetch_optional(pool)
        .await?;
        return Ok(row);
    }

    let row = sqlx::query_as::<_, MediaItemRow>(trusted_sql!(
        r#"SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
           WHERE media_items.id = $1 AND EXISTS (
               SELECT 1
               FROM jsonb_array_elements(
                   CASE WHEN jsonb_typeof(version.media_sources) = 'array'
                        THEN version.media_sources
                        ELSE '[]'::jsonb
                   END
               ) AS source
               WHERE source->>'Id' = $2
           )
           LIMIT 1"#
    ))
    .bind(entity_id)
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

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MigrationMediaCandidate {
    pub version_id: i64,
    pub entity_id: i64,
    pub library_id: i64,
    pub media_type: String,
    pub user_data_key: String,
    pub provider_ids: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct MigrationSeasonTarget {
    pub id: i64,
    pub index_number: Option<i32>,
}

impl MigrationSeasonTarget {
    /// An earlier episode may have supplied the number of an explicit
    /// parent. Only an implicit parent requires an unnumbered, unmarked row.
    pub async fn find_without_season_number(
        pool: &PgPool,
        library_id: i64,
        series_id: i64,
        source_server_id: &str,
        source_season_id: Option<&str>,
    ) -> AppResult<Option<Self>> {
        Self::find_for_import(
            pool,
            library_id,
            series_id,
            source_server_id,
            source_season_id,
            None,
        )
        .await
    }

    /// An exact source identity outranks a numbered fallback, including when
    /// the source supplies a season number for the first time on re-import.
    pub async fn find_for_import(
        pool: &PgPool,
        library_id: i64,
        series_id: i64,
        source_server_id: &str,
        source_season_id: Option<&str>,
        number: Option<i32>,
    ) -> AppResult<Option<Self>> {
        Ok(sqlx::query_as(
            r#"WITH seasons AS (
                   SELECT v.id, e.index_number,
                          e.extra_data->'LinlangEmbyImport'->>'ItemId' AS source_id,
                          e.extra_data->'LinlangEmbyImport'->>'ServerId' AS server_id
                   FROM media_entities e
                   JOIN media_versions v ON v.entity_id = e.id
                   WHERE e.library_id = $1 AND e.type = 'Season' AND e.series_id = $2
                     AND v.is_synthetic
               )
               SELECT id, index_number FROM seasons
               WHERE (server_id = $3 AND source_id = $4)
                  OR (index_number = $5 AND ($4::text IS NULL OR source_id IS NULL))
                  OR ($4 IS NULL AND $5::integer IS NULL
                      AND index_number IS NULL AND source_id IS NULL)
               ORDER BY CASE WHEN server_id = $3 AND source_id = $4 THEN 0 ELSE 1 END, id
               LIMIT 1"#,
        )
        .bind(library_id)
        .bind(series_id)
        .bind(source_server_id)
        .bind(source_season_id)
        .bind(number)
        .fetch_optional(pool)
        .await?)
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TvChildMigrationCandidate {
    pub series_provider: String,
    pub series_external_id: String,
    pub version_id: i64,
    pub entity_id: i64,
    pub library_id: i64,
    pub media_type: String,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
    pub user_data_key: String,
    pub series_provider_ids: serde_json::Value,
    pub provider_ids: serde_json::Value,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlaybackHistoryItemMeta {
    pub item_id: i64,
    pub entity_id: i64,
    pub series_id: Option<i64>,
    pub series_name: Option<String>,
}

/// Resolves source Emby item IDs previously imported from `source_server_id`
/// using `media_entities.extra_data->'LinlangEmbyImport'`.
pub async fn version_candidates_by_emby_import(
    pool: &PgPool,
    source_server_id: &str,
    source_item_ids: &[String],
) -> AppResult<HashMap<String, Vec<MigrationMediaCandidate>>> {
    if source_item_ids.is_empty() {
        return Ok(HashMap::new());
    }
    #[derive(sqlx::FromRow)]
    struct Row {
        source_item_id: String,
        #[sqlx(flatten)]
        candidate: MigrationMediaCandidate,
    }
    let rows = sqlx::query_as::<_, Row>(
        r#"SELECT e.extra_data->'LinlangEmbyImport'->>'ItemId' AS source_item_id,
                  e.primary_version_id AS version_id,
                  e.id AS entity_id,
                  e.library_id,
                  e.type AS media_type,
                  e.user_data_key,
                  e.provider_ids
             FROM media_entities e
            WHERE e.primary_version_id IS NOT NULL
              AND e.extra_data->'LinlangEmbyImport'->>'ServerId' = $1
              AND e.extra_data->'LinlangEmbyImport'->>'ItemId' = ANY($2)
            ORDER BY e.date_created ASC, e.id ASC"#,
    )
    .bind(source_server_id)
    .bind(source_item_ids)
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<String, Vec<MigrationMediaCandidate>> = HashMap::new();
    for row in rows {
        map.entry(row.source_item_id)
            .or_default()
            .push(row.candidate);
    }
    Ok(map)
}

/// Resolves remapped physical file paths to candidate versions with their
/// library, media type, canonical key, and provider IDs (preserving cross-library
/// candidates so callers can disambiguate or detect ambiguity).
pub async fn version_candidates_by_paths(
    pool: &PgPool,
    paths: &[String],
) -> AppResult<HashMap<String, Vec<MigrationMediaCandidate>>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    #[derive(sqlx::FromRow)]
    struct Row {
        path: String,
        #[sqlx(flatten)]
        candidate: MigrationMediaCandidate,
    }
    let rows = sqlx::query_as::<_, Row>(
        r#"SELECT v.path,
                  v.id AS version_id,
                  e.id AS entity_id,
                  v.library_id,
                  e.type AS media_type,
                  e.user_data_key,
                  e.provider_ids
             FROM media_versions v
             JOIN media_entities e ON e.id = v.entity_id
            WHERE v.path = ANY($1)
            ORDER BY v.date_modified DESC, v.id ASC"#,
    )
    .bind(paths)
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<String, Vec<MigrationMediaCandidate>> = HashMap::new();
    for row in rows {
        map.entry(row.path).or_default().push(row.candidate);
    }
    Ok(map)
}

/// Resolves `(media_type, provider_lower, external_id_lower)` queries for
/// Movie / Series entities via `media_entity_provider_ids`.
pub async fn entity_candidates_by_providers(
    pool: &PgPool,
    queries: &[(String, String, String)],
) -> AppResult<HashMap<(String, String, String), Vec<MigrationMediaCandidate>>> {
    if queries.is_empty() {
        return Ok(HashMap::new());
    }
    let media_types: Vec<String> = queries.iter().map(|(t, _, _)| t.clone()).collect();
    let providers: Vec<String> = queries.iter().map(|(_, p, _)| p.clone()).collect();
    let ext_ids: Vec<String> = queries.iter().map(|(_, _, e)| e.clone()).collect();
    #[derive(sqlx::FromRow)]
    struct Row {
        provider: String,
        external_id: String,
        #[sqlx(flatten)]
        candidate: MigrationMediaCandidate,
    }
    let rows = sqlx::query_as::<_, Row>(
        r#"SELECT q.media_type,
                  q.provider,
                  q.external_id,
                  e.primary_version_id AS version_id,
                  e.id AS entity_id,
                  e.library_id,
                  e.user_data_key,
                  e.provider_ids
             FROM UNNEST($1::text[], $2::text[], $3::text[]) AS q(media_type, provider, external_id)
             JOIN media_entity_provider_ids p
               ON p.media_type = q.media_type
              AND LOWER(p.provider) = LOWER(q.provider)
              AND LOWER(p.external_id) = LOWER(q.external_id)
             JOIN media_entities e ON e.id = p.entity_id
            WHERE e.primary_version_id IS NOT NULL
            ORDER BY e.date_created ASC, e.id ASC"#,
    )
    .bind(&media_types)
    .bind(&providers)
    .bind(&ext_ids)
    .fetch_all(pool)
    .await?;

    let mut map: HashMap<(String, String, String), Vec<MigrationMediaCandidate>> = HashMap::new();
    for row in rows {
        let key = (
            row.candidate.media_type.clone(),
            row.provider.to_ascii_lowercase(),
            row.external_id.to_ascii_lowercase(),
        );
        map.entry(key).or_default().push(row.candidate);
    }
    Ok(map)
}

/// Resolves Season and Episode candidates via parent `Series` provider bindings
/// with SQL-side filtering by `(media_type, parent_index_number, index_number)`
/// so large shows do not materialize unrelated episodes.
pub type TvChildProviderQuery = (String, String, String, Option<i32>, Option<i32>);

pub async fn tv_child_candidates_by_series_providers(
    pool: &PgPool,
    queries: &[TvChildProviderQuery],
) -> AppResult<Vec<TvChildMigrationCandidate>> {
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let providers: Vec<String> = queries.iter().map(|(p, _, _, _, _)| p.clone()).collect();
    let ext_ids: Vec<String> = queries.iter().map(|(_, e, _, _, _)| e.clone()).collect();
    let media_types: Vec<String> = queries.iter().map(|(_, _, t, _, _)| t.clone()).collect();
    let parent_indices: Vec<Option<i32>> = queries.iter().map(|(_, _, _, p, _)| *p).collect();
    let child_indices: Vec<Option<i32>> = queries.iter().map(|(_, _, _, _, i)| *i).collect();
    let rows = sqlx::query_as::<_, TvChildMigrationCandidate>(
        r#"SELECT LOWER(sp.provider) AS series_provider,
                  LOWER(sp.external_id) AS series_external_id,
                  child.primary_version_id AS version_id,
                  child.id AS entity_id,
                  child.library_id,
                  child.type AS media_type,
                  child.parent_index_number,
                  child.index_number,
                  child.user_data_key,
                  se.provider_ids AS series_provider_ids,
                  child.provider_ids AS provider_ids
             FROM UNNEST($1::text[], $2::text[], $3::text[], $4::integer[], $5::integer[])
                  AS q(provider, external_id, media_type, parent_index_number, index_number)
             JOIN media_entity_provider_ids sp
               ON sp.media_type = 'Series'
              AND LOWER(sp.provider) = LOWER(q.provider)
              AND LOWER(sp.external_id) = LOWER(q.external_id)
             JOIN media_entities se ON se.id = sp.entity_id
             JOIN media_versions sv ON sv.entity_id = se.id
             JOIN media_entities child
               ON child.series_id = sv.id
              AND child.type = q.media_type
              AND child.index_number IS NOT DISTINCT FROM q.index_number
              AND (
                  q.media_type = 'Season'
                  OR child.parent_index_number IS NOT DISTINCT FROM q.parent_index_number
              )
            WHERE child.primary_version_id IS NOT NULL
            ORDER BY child.date_created ASC, child.id ASC"#,
    )
    .bind(&providers)
    .bind(&ext_ids)
    .bind(&media_types)
    .bind(&parent_indices)
    .bind(&child_indices)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Loads local playback reporting metadata for verified version IDs.
pub async fn playback_history_item_meta_by_versions(
    pool: &PgPool,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, PlaybackHistoryItemMeta>> {
    if version_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, PlaybackHistoryItemMeta>(
        r#"SELECT mv.id AS item_id,
                  mv.entity_id,
                  me.series_id,
                  se.name AS series_name
             FROM media_versions mv
             JOIN media_entities me ON me.id = mv.entity_id
             LEFT JOIN media_versions sv ON sv.id = me.series_id
             LEFT JOIN media_entities se ON se.id = sv.entity_id
            WHERE mv.id = ANY($1)"#,
    )
    .bind(version_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.item_id, r)).collect())
}

pub async fn get_by_path_in_library(
    pool: &PgPool,
    library_id: i64,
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

/// One snapshot per finalization page, so existing episode paths and new
/// insertions get the same cast/artwork eligibility on every import.
pub async fn locked_hierarchy_targets(pool: &PgPool, ids: &[i64]) -> AppResult<HashMap<i64, i64>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (i64, i64)>(
        r#"SELECT v.id, e.id FROM media_versions v
           JOIN media_entities e ON e.id = v.entity_id
           WHERE v.id = ANY($1) AND e.type IN ('Series', 'Season') AND e.is_locked"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Returns whether the canonical entity backing `version_id` has `is_locked = TRUE`.
pub async fn is_version_locked(pool: &PgPool, version_id: i64) -> AppResult<bool> {
    let locked = sqlx::query_scalar::<_, bool>(
        r#"SELECT entity.is_locked
             FROM media_versions version
             JOIN media_entities entity ON entity.id = version.entity_id
            WHERE version.id = $1"#,
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?
    .unwrap_or(false);
    Ok(locked)
}

#[derive(Debug, sqlx::FromRow)]
pub struct ScannerMediaItemRow {
    pub id: i64,
    pub entity_id: i64,
    pub name: String,
    pub r#type: String,
    pub parent_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub production_year: Option<i32>,
    pub path: String,
    pub provider_ids: JsonValue,
    pub image_tags: JsonValue,
    pub backdrop_image_tags: JsonValue,
    pub media_streams: JsonValue,
    pub size: Option<i64>,
    pub strm_target: Option<String>,
    pub extra_data: JsonValue,
}

/// Compact batch projection for full-library reconciliation. Scanner decisions
/// do not need people, genres, chapters, or artwork arrays from the API
/// projection.
pub async fn get_scanner_items_by_paths(
    pool: &PgPool,
    library_id: i64,
    paths: &[String],
) -> AppResult<Vec<ScannerMediaItemRow>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"SELECT version.id, version.entity_id, entity.name, entity.type AS "type",
                  entity.parent_id, entity.series_id, entity.season_id,
                  entity.index_number, entity.parent_index_number,
                  entity.production_year, version.path,
                  entity.provider_ids, entity.image_tags, entity.backdrop_image_tags,
                  version.media_streams,
                  version.size, version.strm_target,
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
pub async fn entity_id_for_version(pool: &PgPool, version_id: i64) -> AppResult<Option<i64>> {
    sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1")
        .bind(version_id)
        .fetch_optional(pool)
        .await
        .map_err(AppError::DatabaseError)
}

/// Resolve the canonical `user_data_key` for each requested version ID.
pub async fn user_data_keys_for_versions(
    pool: &PgPool,
    version_ids: &[i64],
) -> AppResult<HashMap<i64, String>> {
    if version_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (i64, String)>(
        r#"SELECT version.id, entity.user_data_key
             FROM media_versions version
             JOIN media_entities entity ON entity.id = version.entity_id
            WHERE version.id = ANY($1)"#,
    )
    .bind(version_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Filter a batch of candidate version IDs down to the ones that currently
/// exist in `media_versions`.
pub async fn existing_version_ids(pool: &PgPool, ids: &[i64]) -> AppResult<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_scalar::<_, i64>("SELECT id FROM media_versions WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Read the `provider_ids` JSON object for the entity backing a version.
pub async fn get_provider_ids_for_version(
    pool: &PgPool,
    version_id: i64,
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

/// Return one representative version and its type per entity, parents first.
pub async fn get_recursive_refresh_version_ids(
    pool: &PgPool,
    item_id: i64,
    item_type: &str,
) -> AppResult<Vec<(i64, String)>> {
    let relation = match item_type {
        "Series" => "entity.series_id",
        "Season" => "entity.season_id",
        _ => return Ok(vec![(item_id, item_type.to_owned())]),
    };
    let sql = trusted_sql!(
        r#"WITH targets AS (
               SELECT DISTINCT ON (version.entity_id)
                      version.id, entity.type, entity.parent_index_number,
                      entity.index_number, entity.sort_name, entity.name
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                WHERE version.id = $1 OR entity.parent_id = $1 OR {relation} = $1
                ORDER BY version.entity_id, (version.id = $1) DESC, version.id
           )
           SELECT id, type FROM targets
           ORDER BY CASE type WHEN 'Series' THEN 0 WHEN 'Season' THEN 1 ELSE 2 END,
                    parent_index_number NULLS FIRST, index_number NULLS FIRST,
                    sort_name NULLS LAST, name"#
    );
    Ok(sqlx::query_as(sql).bind(item_id).fetch_all(pool).await?)
}

/// List episodes that have detected intro markers (`intro_end_ticks > intro_start_ticks`)
/// directly from indexed typed skip-marker columns without scanning JSONB chapters.
pub async fn list_episode_intros(pool: &PgPool) -> AppResult<Vec<(i64, String, i64, i64)>> {
    let rows: Vec<(i64, String, i64, i64)> = sqlx::query_as(
        r#"SELECT version.id,
                  COALESCE(version.path, '') AS path,
                  COALESCE(version.intro_start_ticks, 0) AS intro_start,
                  version.intro_end_ticks AS intro_end
           FROM media_versions version
           WHERE version.entity_type = 'Episode'
             AND version.intro_end_ticks IS NOT NULL
             AND version.intro_end_ticks > COALESCE(version.intro_start_ticks, 0)
           ORDER BY COALESCE(version.path, ''), version.id"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Collect distinct non-null filesystem paths for a folder item and all descendants.
pub async fn get_item_tree_paths(pool: &PgPool, item_id: i64) -> AppResult<Vec<String>> {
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
pub async fn get_item_tree_ids(pool: &PgPool, item_id: i64) -> AppResult<Vec<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar(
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

/// Ordered primary episode version IDs grouped by `series_id` (one entry per
/// logical Episode `user_data_key` so multi-version episodes — even before
/// remote scraping merges separate entities — do not duplicate when expanding a
/// Series into a playlist or played batch).
pub async fn get_episode_ids_by_series(
    pool: &PgPool,
    series_ids: &[i64],
) -> AppResult<HashMap<i64, Vec<i64>>> {
    ordered_episode_ids(pool, series_ids, EpisodeParent::Series).await
}

/// Ordered primary episode version IDs grouped by `season_id` (one entry per
/// logical Episode `user_data_key`).
pub async fn get_episode_ids_by_seasons(
    pool: &PgPool,
    season_ids: &[i64],
) -> AppResult<HashMap<i64, Vec<i64>>> {
    ordered_episode_ids(pool, season_ids, EpisodeParent::Season).await
}

enum EpisodeParent {
    Series,
    Season,
}

async fn ordered_episode_ids(
    pool: &PgPool,
    parent_ids: &[i64],
    parent: EpisodeParent,
) -> AppResult<HashMap<i64, Vec<i64>>> {
    if parent_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = episode_groups_sql(parent, "= ANY($1)");
    let rows = sqlx::query_as::<_, (i64, Vec<i64>)>(sqlx::AssertSqlSafe(sql))
        .bind(parent_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

// The parent column and predicate are fixed SQL fragments. All IDs are bound.
fn episode_groups_sql(parent: EpisodeParent, predicate: &'static str) -> String {
    let (column, season_projection, season_order) = match parent {
        EpisodeParent::Series => (
            "series_id",
            "entity.parent_index_number,",
            "parent_index_number NULLS LAST,",
        ),
        EpisodeParent::Season => ("season_id", "", ""),
    };
    format!(
        r#"WITH logical_episodes AS (
               SELECT DISTINCT ON (entity.{column}, entity.user_data_key)
                      entity.{column},
                      entity.primary_version_id,
                      {season_projection}
                      entity.index_number,
                      entity.sort_name,
                      entity.name,
                      entity.id
                 FROM media_entities entity
                WHERE entity.type = 'Episode'
                  AND entity.{column} {predicate}
                  AND entity.primary_version_id IS NOT NULL
                ORDER BY entity.{column}, entity.user_data_key, entity.date_created ASC, entity.id ASC
           )
           SELECT {column} AS parent_id, ARRAY_AGG(primary_version_id ORDER BY
                    {season_order}
                    index_number NULLS LAST,
                    sort_name NULLS LAST,
                    name,
                    id) AS episode_ids
             FROM logical_episodes
            GROUP BY {column}"#
    )
}

#[derive(sqlx::FromRow)]
pub struct PlaylistTarget {
    pub id: i64,
    pub library_id: i64,
    pub item_ids: Vec<i64>,
}

/// Resolve files and expand both kinds of TV folders in one snapshot. Only
/// requested folders participate in the logical episode grouping above.
pub async fn playlist_targets(
    pool: &PgPool,
    ids: &[i64],
) -> AppResult<HashMap<i64, PlaylistTarget>> {
    let series = episode_groups_sql(
        EpisodeParent::Series,
        "IN (SELECT id FROM targets WHERE type = 'Series')",
    );
    let seasons = episode_groups_sql(
        EpisodeParent::Season,
        "IN (SELECT id FROM targets WHERE type = 'Season')",
    );
    let rows = sqlx::query_as::<_, PlaylistTarget>(trusted_sql!(
        r#"WITH targets AS (
               SELECT version.id, media_items.type, media_items.library_id
               FROM {MEDIA_ITEM_FROM} WHERE version.id = ANY($1)
           ), children AS (({series}) UNION ALL ({seasons}))
           SELECT t.id, t.library_id,
                  CASE WHEN t.type IN ('Series', 'Season')
                       THEN COALESCE(c.episode_ids, ARRAY[]::bigint[])
                       ELSE ARRAY[t.id] END AS item_ids
           FROM targets t LEFT JOIN children c ON c.parent_id = t.id"#
    ))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|row| (row.id, row)).collect())
}

/// Find non-folder items of the same type sharing at least one genre with `item_id`,
/// ordered by community rating and creation date.
#[allow(clippy::too_many_arguments)]
pub async fn get_similar_items(
    pool: &PgPool,
    item_id: i64,
    item_type: &str,
    visible_libraries: &[i64],
    rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    limit: i64,
) -> AppResult<Vec<MediaItemRow>> {
    get_similar_items_projected(
        pool,
        item_id,
        item_type,
        visible_libraries,
        rating_limit,
        policy_tags,
        policy_inclusive,
        limit,
        false,
    )
    .await
}

/// Projection-aware variant of [`get_similar_items`] omitting wide TOAST JSONB
/// columns when `lite_projection` is `true`.
#[allow(clippy::too_many_arguments)]
pub async fn get_similar_items_projected(
    pool: &PgPool,
    item_id: i64,
    item_type: &str,
    visible_libraries: &[i64],
    rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    limit: i64,
    lite_projection: bool,
) -> AppResult<Vec<MediaItemRow>> {
    if visible_libraries.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let select_cols = select_cols_for(lite_projection);
    let (normalized_tags, policy_filter) =
        crate::repo::positional_policy_filter("media_items", 5, policy_tags, policy_inclusive);
    let partial_genres_guard = if matches!(item_type, "Movie" | "Series") {
        "AND media_items.type = ANY(ARRAY['Movie'::text, 'Series'::text]) \
         AND jsonb_typeof(media_items.genres) = 'array' \
         AND media_items.genres <> '[]'::jsonb"
    } else {
        ""
    };
    let similar_sql = format!(
        r#"WITH ranked_entities AS (
               SELECT media_items.id,
                      media_items.primary_version_id,
                      media_items.community_rating,
                      media_items.date_created
                 FROM media_entities media_items
                WHERE media_items.primary_version_id IS NOT NULL
                  AND media_items.id <> (SELECT entity_id FROM media_versions WHERE id = $1)
                  AND media_items.type = $2
                  {partial_genres_guard}
                  AND media_items.library_id = ANY($4)
                  AND (media_items.type = 'Series' OR media_items.is_folder = FALSE)
                  AND media_items.genres ?| (
                      SELECT array_agg(g)
                        FROM jsonb_array_elements_text(
                            COALESCE(
                                (
                                    SELECT CASE
                                               WHEN jsonb_typeof(entity.genres) = 'array' THEN entity.genres
                                               ELSE '[]'::jsonb
                                           END
                                      FROM media_versions selected
                                      JOIN media_entities entity ON entity.id = selected.entity_id
                                     WHERE selected.id = $1
                                ),
                                '[]'::jsonb
                            )
                        ) AS g
                  )
                  AND {policy_filter}
                ORDER BY media_items.community_rating DESC NULLS LAST,
                         media_items.date_created DESC,
                         media_items.id ASC
                LIMIT $3
           )
           SELECT {select_cols}
             FROM ranked_entities
             JOIN media_versions version ON version.id = ranked_entities.primary_version_id
             JOIN media_entities media_items ON media_items.id = ranked_entities.id
            ORDER BY ranked_entities.community_rating DESC NULLS LAST,
                     ranked_entities.date_created DESC,
                     ranked_entities.id ASC"#,
    );
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(similar_sql))
        .bind(item_id)
        .bind(item_type)
        .bind(limit)
        .bind(visible_libraries)
        .bind(rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Count non-synthetic physical media versions in a library (used by mount-anomaly guard).
pub async fn count_library_physical_versions(pool: &PgPool, library_id: i64) -> AppResult<usize> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_versions WHERE library_id = $1 AND path IS NOT NULL AND is_synthetic = FALSE",
    )
    .bind(library_id)
    .fetch_one(pool)
    .await?;
    Ok(usize::try_from(count.max(0)).unwrap_or(usize::MAX))
}

/// Keyset-paginated read of playable non-folder video items in a library
/// ordered by `(date_created ASC, version.id ASC)`, avoiding `OFFSET` scans
/// during background preview extraction.
pub async fn list_library_video_items_after(
    pool: &PgPool,
    library_id: i64,
    item_types: &[&str],
    after: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    limit: i64,
) -> AppResult<Vec<MediaItemRow>> {
    if limit <= 0 || item_types.is_empty() {
        return Ok(Vec::new());
    }
    let after_created = after.map(|(created, _)| created);
    let after_id = after.map(|(_, id)| id);
    let sql = format!(
        r#"SELECT {SELECT_COLS}
           FROM {MEDIA_ITEM_FROM}
           WHERE media_items.library_id = $1
             AND media_items.type = ANY($2)
             AND media_items.is_folder = FALSE
             AND ($3::timestamptz IS NULL
                  OR (media_items.date_created, version.id) > ($3, $4))
           ORDER BY media_items.date_created ASC, version.id ASC
           LIMIT $5"#
    );
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(item_types)
        .bind(after_created)
        .bind(after_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Keyset-paginated read of `(id, path)` for non-synthetic physical
/// versions in a library, bounding reconciliation memory on 150k+ libraries.
/// Splits initial vs continuation SQL shapes so prepared generic plans always
/// push `id > $2` into `media_versions_library_id_idx (library_id, id)`.
pub async fn list_library_physical_paths_after(
    pool: &PgPool,
    library_id: i64,
    after_id: Option<i64>,
    limit: i64,
) -> AppResult<Vec<(i64, String)>> {
    let rows = if let Some(after_id) = after_id {
        sqlx::query_as::<_, (i64, String)>(
            r#"SELECT id, path
               FROM media_versions
               WHERE library_id = $1
                 AND id > $2
                 AND path IS NOT NULL
                 AND is_synthetic = FALSE
               ORDER BY id ASC
               LIMIT $3"#,
        )
        .bind(library_id)
        .bind(after_id)
        .bind(limit)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as::<_, (i64, String)>(
            r#"SELECT id, path
               FROM media_versions
               WHERE library_id = $1
                 AND path IS NOT NULL
                 AND is_synthetic = FALSE
               ORDER BY id ASC
               LIMIT $2"#,
        )
        .bind(library_id)
        .bind(limit)
        .fetch_all(pool)
        .await?
    };
    Ok(rows)
}

/// Look up an existing canonical entity's primary version by normalized
/// provider identity within the same library and media type.
pub async fn find_canonical_entity_row_by_provider(
    pool: &PgPool,
    library_id: i64,
    item_type: &str,
    provider: &str,
    external_id: &str,
) -> AppResult<Option<MediaItemRow>> {
    let provider = provider.trim().to_ascii_lowercase();
    let external_id = external_id.trim().to_ascii_lowercase();
    if provider.is_empty() || external_id.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        r#"SELECT {SELECT_COLS}
           FROM media_entity_provider_ids identity
           JOIN media_entities media_items ON media_items.id = identity.entity_id
           JOIN media_versions version ON version.id = media_items.primary_version_id
           WHERE identity.library_id = $1
             AND identity.media_type = $2
             AND identity.provider = $3
             AND identity.external_id = $4
             AND media_items.primary_version_id IS NOT NULL
           LIMIT 1"#
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(item_type)
        .bind(&provider)
        .bind(&external_id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Look up an already-scraped Episode entity matching `(series_id, season, episode)`
/// within `library_id` so newly ingested multi-version episode files can bind
/// directly without re-scraping remote providers.
pub async fn find_scraped_episode_by_hierarchy(
    pool: &PgPool,
    library_id: i64,
    series_id: i64,
    season_number: i32,
    episode_number: i32,
) -> AppResult<Option<MediaItemRow>> {
    let sql = format!(
        r#"SELECT {SELECT_COLS}
           FROM media_entities media_items
           JOIN media_versions version ON version.id = media_items.primary_version_id
           WHERE media_items.library_id = $1
             AND media_items.type = 'Episode'
             AND media_items.series_id = $2
             AND media_items.parent_index_number = $3
             AND media_items.index_number = $4
             AND media_items.provider_ids <> '{{}}'::jsonb
             AND media_items.primary_version_id IS NOT NULL
           ORDER BY media_items.date_created ASC, version.id ASC
           LIMIT 1"#
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(series_id)
        .bind(season_number)
        .bind(episode_number)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Look up an existing scanner-owned synthetic `Series` container by its exact
/// folder path (preserves identity after online directory renames regardless of
/// title language or added/changed year markers).
pub async fn find_synthetic_series_by_path(
    pool: &PgPool,
    library_id: i64,
    folder_path: &str,
) -> AppResult<Option<MediaItemRow>> {
    let trimmed = folder_path.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let sql = format!(
        r#"SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
           WHERE media_items.library_id = $1
             AND media_items.type = 'Series'
             AND version.is_synthetic = TRUE
             AND version.path = $2
           ORDER BY version.id ASC
           LIMIT 1"#
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(trimmed)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Look up an existing scanner-owned synthetic `Series` container by any of the
/// supplied `(provider, external_id)` pairs (ordered by caller preference),
/// rejecting any candidate that holds a conflicting trusted provider ID against
/// the full incoming `provider_ids` set (e.g. incoming `{Tmdb: 222, Imdb: tt1}`
/// will never match existing `{Tmdb: 111, Imdb: tt1}` via the weaker IMDb ID).
pub async fn find_synthetic_series_by_provider_ids(
    pool: &PgPool,
    library_id: i64,
    provider_ids: &[(String, String)],
) -> AppResult<Option<MediaItemRow>> {
    let normalized: Vec<(String, String)> = provider_ids
        .iter()
        .filter_map(|(provider, external_id)| {
            let p = provider.trim().to_ascii_lowercase();
            let id = external_id.trim().to_ascii_lowercase();
            (!p.is_empty() && !id.is_empty()).then_some((p, id))
        })
        .collect();
    if normalized.is_empty() {
        return Ok(None);
    }
    let inc_providers: Vec<String> = normalized.iter().map(|(p, _)| p.clone()).collect();
    let inc_external_ids: Vec<String> = normalized.iter().map(|(_, id)| id.clone()).collect();

    for (provider, external_id) in &normalized {
        let sql = format!(
            r#"SELECT {SELECT_COLS}
               FROM media_entity_provider_ids identity
               JOIN media_entities media_items ON media_items.id = identity.entity_id
               JOIN media_versions version ON version.entity_id = media_items.id
               WHERE identity.library_id = $1
                 AND identity.media_type = 'Series'
                 AND identity.provider = $2
                 AND identity.external_id = $3
                 AND version.is_synthetic = TRUE
                 AND NOT EXISTS (
                     SELECT 1
                       FROM media_entity_provider_ids mp
                       JOIN UNNEST($4::text[], $5::text[]) AS inc(provider, external_id)
                         ON mp.provider = inc.provider
                        AND mp.external_id <> inc.external_id
                      WHERE mp.entity_id = media_items.id
                 )
               ORDER BY version.id ASC
               LIMIT 1"#
        );
        if let Some(row) = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
            .bind(library_id)
            .bind(provider)
            .bind(external_id)
            .bind(&inc_providers)
            .bind(&inc_external_ids)
            .fetch_optional(pool)
            .await?
        {
            return Ok(Some(row));
        }
    }
    Ok(None)
}

/// Look up an existing scanner-owned synthetic `Series` container by parsed/display/original
/// name and compatible optional year. Allows an unscraped `production_year IS NULL`
/// series to absorb a newly added folder year (e.g. `绝命毒师` -> `绝命毒师 (2008)`)
/// while still keeping distinct-year shows separate (e.g. 2001 vs 2005) and
/// rejecting candidates whose trusted provider IDs conflict with `incoming_provider_ids`.
pub async fn find_synthetic_series_by_name_and_year(
    pool: &PgPool,
    library_id: i64,
    name: &str,
    year: Option<i32>,
    incoming_provider_ids: &[(String, String)],
) -> AppResult<Option<MediaItemRow>> {
    let inc_providers: Vec<String> = incoming_provider_ids
        .iter()
        .map(|(p, _)| p.trim().to_ascii_lowercase())
        .collect();
    let inc_external_ids: Vec<String> = incoming_provider_ids
        .iter()
        .map(|(_, id)| id.trim().to_ascii_lowercase())
        .collect();
    let sql = format!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE media_items.library_id = $1
           AND media_items.type = 'Series'
           AND version.is_synthetic = TRUE
           AND (
               lower(media_items.name) = lower($2)
               OR lower(COALESCE(media_items.original_title, '')) = lower($2)
               OR lower(COALESCE(media_items.extra_data->>'ParsedName', '')) = lower($2)
           )
           AND (
               $3::INTEGER IS NULL
               OR media_items.production_year IS NULL
               OR media_items.production_year = $3
               OR media_items.extra_data->>'ParsedYear' = $3::TEXT
           )
           AND NOT EXISTS (
               SELECT 1
                 FROM media_entity_provider_ids mp
                 JOIN UNNEST($4::text[], $5::text[]) AS inc(provider, external_id)
                   ON mp.provider = inc.provider
                  AND mp.external_id <> inc.external_id
                WHERE mp.entity_id = media_items.id
           )
         ORDER BY
           CASE
               WHEN $3::INTEGER IS NOT NULL AND media_items.production_year = $3 THEN 0
               WHEN $3::INTEGER IS NOT NULL AND media_items.extra_data->>'ParsedYear' = $3::TEXT THEN 1
               ELSE 2
           END,
           version.id ASC
         LIMIT 1"
    );
    let row = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(library_id)
        .bind(name)
        .bind(year)
        .bind(&inc_providers)
        .bind(&inc_external_ids)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Look up an existing scanner-owned synthetic `Season` container by series and
/// optional season number (handling `None` / "Season Unknown" via `IS NOT DISTINCT FROM`).
pub async fn find_synthetic_season_by_number(
    pool: &PgPool,
    library_id: i64,
    series_id: i64,
    season_number: Option<i32>,
) -> AppResult<Option<MediaItemRow>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM {MEDIA_ITEM_FROM}
         WHERE media_items.library_id = $1
           AND media_items.type = 'Season'
           AND media_items.series_id = $2
           AND media_items.index_number IS NOT DISTINCT FROM $3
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
    pub id: i64,
    pub name: String,
    pub provider_ids: JsonValue,
}

#[derive(Debug, sqlx::FromRow)]
pub struct MarkerEpisodeRow {
    pub id: i64,
    pub path: Option<String>,
    pub strm_target: Option<String>,
    pub run_time_ticks: Option<i64>,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
    pub intro_end_ticks: Option<i64>,
    pub credits_start_ticks: Option<i64>,
}

pub async fn list_marker_series(
    pool: &PgPool,
    library_ids: &[i64],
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
    series_id: i64,
) -> AppResult<Vec<MarkerEpisodeRow>> {
    let rows = sqlx::query_as::<_, MarkerEpisodeRow>(
        r#"SELECT version.id, version.path, version.strm_target,
                  version.run_time_ticks, entity.parent_index_number, entity.index_number,
                  version.intro_end_ticks, version.credits_start_ticks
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

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CatchUpEpisodeRow {
    pub id: i64,
    pub name: String,
    pub overview: Option<String>,
    pub image_tags: JsonValue,
    pub production_year: Option<i32>,
    pub index_number: Option<i32>,
    pub path: Option<String>,
    pub date_created: chrono::DateTime<chrono::Utc>,
}

/// Fetch one keyset-paginated slice of unlocked recent episodes in `library_id`
/// that were either added or aired within the last `lookback_days` days.
///
/// Keyset pagination (`(date_created, primary_version_id) < cursor`) aligned
/// with `media_entities_recent_episodes_idx` so large libraries never starve
/// older incomplete episodes inside the lookback window.
pub async fn list_recent_episodes_for_catch_up_page(
    pool: &PgPool,
    library_id: i64,
    lookback_days: i32,
    cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    limit: i64,
) -> AppResult<Vec<CatchUpEpisodeRow>> {
    let days = lookback_days.clamp(1, 365);
    let cursor_date = cursor.map(|(dt, _)| dt);
    let cursor_id = cursor.map(|(_, id)| id);
    let rows = sqlx::query_as::<_, CatchUpEpisodeRow>(
        r#"SELECT version.id,
                  entity.name,
                  entity.overview,
                  entity.image_tags,
                  entity.production_year,
                  entity.index_number,
                  version.path,
                  entity.date_created
           FROM media_entities entity
           JOIN media_versions version ON version.id = entity.primary_version_id
           WHERE entity.library_id = $1
             AND entity.type = 'Episode'
             AND entity.primary_version_id IS NOT NULL
             AND NOT entity.is_locked
             AND (entity.scrape_next_retry_at IS NULL OR entity.scrape_next_retry_at <= NOW())
             AND (
                 entity.date_created >= NOW() - make_interval(days => $2)
                 OR (
                     entity.premiere_date IS NOT NULL
                     AND entity.premiere_date >= NOW() - make_interval(days => $2)
                     AND entity.premiere_date <= NOW() + INTERVAL '2 days'
                 )
             )
             AND (
                 $3::timestamptz IS NULL
                 OR (entity.date_created, entity.primary_version_id) < ($3, $4)
             )
           ORDER BY entity.date_created DESC, entity.primary_version_id DESC
           LIMIT $5"#,
    )
    .bind(library_id)
    .bind(days)
    .bind(cursor_date)
    .bind(cursor_id)
    .bind(limit.clamp(1, 2000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Escape a directory prefix for `LIKE $pattern ESCAPE '\'`, enforcing a
/// trailing `/` boundary so `/media/Movies` never matches `/media/Movies2`.
pub(crate) fn directory_like_pattern(dir_prefix: &str) -> String {
    let trimmed = dir_prefix.trim_end_matches('/');
    let base = if trimmed.is_empty() { "/" } else { trimmed };
    let mut escaped = String::with_capacity(base.len() + 2);
    for ch in base.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    if !escaped.ends_with('/') {
        escaped.push('/');
    }
    escaped.push('%');
    escaped
}

/// Count all physical media file versions in `library_id` residing directly or
/// recursively under `dir_prefix`.
pub async fn count_library_paths_under_prefix(
    pool: &PgPool,
    library_id: i64,
    dir_prefix: &str,
) -> AppResult<usize> {
    let pattern = directory_like_pattern(dir_prefix);
    let count = sqlx::query_scalar::<_, i64>(
        r#"SELECT COUNT(*)
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND version.is_synthetic = FALSE
             AND version.path IS NOT NULL
             AND version.path LIKE $2 ESCAPE '\'"#,
    )
    .bind(library_id)
    .bind(pattern)
    .fetch_one(pool)
    .await?;
    Ok(count.max(0) as usize)
}

/// Lists physical media file paths in `library_id` residing directly or
/// recursively under `dir_prefix`, capped at `limit` rows.
pub async fn list_library_paths_under_prefix(
    pool: &PgPool,
    library_id: i64,
    dir_prefix: &str,
    limit: i64,
) -> AppResult<Vec<String>> {
    let pattern = directory_like_pattern(dir_prefix);
    let rows = sqlx::query_scalar::<_, String>(
        r#"SELECT version.path
           FROM media_versions version
           JOIN media_entities entity ON entity.id = version.entity_id
           WHERE entity.library_id = $1
             AND version.is_synthetic = FALSE
             AND version.path IS NOT NULL
             AND version.path LIKE $2 ESCAPE '\'
           ORDER BY version.id
           LIMIT $3"#,
    )
    .bind(library_id)
    .bind(pattern)
    .bind(limit.clamp(1, 5000))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod prefix_tests {
    use super::directory_like_pattern;

    #[test]
    fn directory_like_pattern_escapes_wildcards_and_adds_slash_boundary() {
        assert_eq!(directory_like_pattern("/media/Movies"), "/media/Movies/%");
        assert_eq!(
            directory_like_pattern("/media/Movies///"),
            "/media/Movies/%"
        );
        assert_eq!(directory_like_pattern("/"), "/%");
        assert_eq!(
            directory_like_pattern(r"/media/100%_test\dir"),
            r"/media/100\%\_test\\dir/%"
        );
    }
}
