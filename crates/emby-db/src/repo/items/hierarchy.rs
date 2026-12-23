//! TV folder metadata/counts, library root entity counts, and NextUp queries.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use super::{SELECT_COLS, inherited_parental_rating_value_sql};
use crate::models::MediaItemRow;

#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct TvFolderCountRow {
    pub item_id: Uuid,
    pub child_count: i64,
    pub recursive_item_count: i64,
    pub series_season_count: i64,
    pub series_episode_count: i64,
    pub unplayed_item_count: i64,
}

/// Fetch one representative Episode file path for each requested Series/Season
/// so TV folders can derive their folder path when not persisted directly.
pub async fn get_tv_folder_child_paths(
    pool: &PgPool,
    series_ids: &[Uuid],
    season_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Option<String>>> {
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Option<String>)>(
        r#"SELECT target.id AS item_id,
                  (
                      SELECT version.path FROM media_versions version
                      JOIN media_entities entity ON entity.id = version.entity_id
                      WHERE entity.series_id = target.id AND entity.type = 'Episode'
                        AND version.path IS NOT NULL AND version.path <> ''
                      ORDER BY entity.parent_index_number NULLS LAST, entity.index_number NULLS LAST, entity.sort_name ASC
                      LIMIT 1
                  ) AS child_path
           FROM unnest($1::uuid[]) AS target(id)
           UNION ALL
           SELECT target.id AS item_id,
                  (
                      SELECT version.path FROM media_versions version
                      JOIN media_entities entity ON entity.id = version.entity_id
                      WHERE entity.type = 'Episode' AND (entity.season_id = target.id OR entity.parent_id = target.id)
                        AND version.path IS NOT NULL AND version.path <> ''
                      ORDER BY entity.index_number NULLS LAST, entity.sort_name ASC
                      LIMIT 1
                  ) AS child_path
           FROM unnest($2::uuid[]) AS target(id)"#,
    )
    .bind(series_ids)
    .bind(season_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Fetch ordered backdrop image tags stored in `images` for Series items whose
/// denormalized `backdrop_image_tags` array is empty.
pub async fn get_series_backdrop_tags(
    pool: &PgPool,
    series_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Vec<String>>> {
    if series_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Vec<String>)>(
        r#"SELECT version.id AS item_id,
                  ARRAY_AGG(image.tag ORDER BY image.image_index ASC) AS backdrop_tags
           FROM media_versions version
           JOIN images image
             ON image.owner_type = 'Entity'
            AND image.owner_id = version.entity_id
            AND lower(image.image_type) = 'backdrop'
           WHERE version.id = ANY($1)
           GROUP BY version.id"#,
    )
    .bind(series_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Collect fallback people arrays from Seasons/Episodes for Series whose own
/// `people` array is empty.
pub async fn get_series_child_people(
    pool: &PgPool,
    series_ids: &[Uuid],
) -> AppResult<Vec<(Uuid, JsonValue)>> {
    if series_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, JsonValue)>(
        r#"WITH ranked AS (
               SELECT entity.series_id AS item_id, entity.people,
                      row_number() OVER (
                        PARTITION BY entity.series_id
                        ORDER BY CASE WHEN entity.type = 'Season' THEN 0 ELSE 1 END,
                                 entity.parent_index_number NULLS LAST, entity.index_number NULLS LAST
                      ) AS row_number
               FROM media_entities entity
               WHERE entity.series_id = ANY($1) AND entity.type IN ('Episode', 'Season')
                 AND jsonb_typeof(entity.people) = 'array' AND jsonb_array_length(entity.people) > 0
           )
           SELECT item_id, people FROM ranked WHERE row_number <= 25 ORDER BY item_id, row_number"#,
    )
    .bind(series_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Average episode runtime ticks for Series/Season items lacking an explicit
/// `run_time_ticks` value.
pub async fn get_tv_folder_avg_runtimes(
    pool: &PgPool,
    series_ids: &[Uuid],
    season_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, Option<i64>>> {
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(HashMap::new());
    }
    #[derive(sqlx::FromRow)]
    struct RuntimeRow {
        item_id: Uuid,
        run_time_ticks: Option<i64>,
    }
    let rows = sqlx::query_as::<_, RuntimeRow>(
        r#"SELECT target.id AS item_id, AVG(version.run_time_ticks)::BIGINT AS run_time_ticks
           FROM unnest($1::uuid[]) AS target(id)
           LEFT JOIN media_entities entity
             ON entity.type = 'Episode' AND entity.series_id = target.id
           LEFT JOIN media_versions version ON version.entity_id = entity.id
           GROUP BY target.id
           UNION ALL
           SELECT target.id AS item_id, AVG(version.run_time_ticks)::BIGINT AS run_time_ticks
           FROM unnest($2::uuid[]) AS target(id)
           LEFT JOIN media_entities entity
             ON entity.type = 'Episode' AND entity.season_id = target.id
           LEFT JOIN media_versions version ON version.entity_id = entity.id
           GROUP BY target.id"#,
    )
    .bind(series_ids)
    .bind(season_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.item_id, row.run_time_ticks))
        .collect())
}

/// Compute season/episode/unplayed child counts for Series and Season folders
/// using separate focused queries so Series-only or Season-only pages avoid
/// `UNION ALL` planning overhead and hit clean single-branch index plans.
/// Enforces the viewer's parental-rating and tag visibility policy so blocked
/// episodes never leak into folder counts or derived `Played` status.
pub async fn get_tv_folder_counts(
    pool: &PgPool,
    series_ids: &[Uuid],
    season_ids: &[Uuid],
    user_id: Uuid,
    policy: crate::repo::VisibilityPolicy<'_>,
) -> AppResult<HashMap<Uuid, TvFolderCountRow>> {
    let mut results = HashMap::with_capacity(series_ids.len() + season_ids.len());
    let normalized_tags = crate::repo::normalize_policy_tags(policy.blocked_tags);
    let policy_filter = crate::repo::policy_filter_sql("entity", "$3", "$4", "$5");

    if !series_ids.is_empty() {
        let rows = sqlx::query_as::<_, TvFolderCountRow>(trusted_sql!(
            r#"SELECT target.id AS item_id,
                      0::BIGINT AS child_count,
                      0::BIGINT AS recursive_item_count,
                      COUNT(entity.id) FILTER (WHERE entity.type = 'Season')::BIGINT AS series_season_count,
                      COUNT(entity.id) FILTER (WHERE entity.type = 'Episode')::BIGINT AS series_episode_count,
                      COUNT(entity.id) FILTER (
                          WHERE entity.type = 'Episode'
                            AND NOT EXISTS (
                                SELECT 1
                                FROM user_item_data u
                                WHERE u.data_key = entity.user_data_key
                                  AND u.user_id = $2
                                  AND u.played = TRUE
                            )
                      )::BIGINT AS unplayed_item_count
               FROM unnest($1::uuid[]) AS target(id)
               LEFT JOIN media_entities entity
                 ON entity.series_id = target.id
                AND {policy_filter}
               GROUP BY target.id"#,
        ))
        .bind(series_ids)
        .bind(user_id)
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .fetch_all(pool)
        .await?;
        for row in rows {
            results.insert(row.item_id, row);
        }
    }

    if !season_ids.is_empty() {
        let rows = sqlx::query_as::<_, TvFolderCountRow>(trusted_sql!(
            r#"SELECT target.id AS item_id,
                      COUNT(entity.id)::BIGINT AS child_count,
                      COUNT(entity.id)::BIGINT AS recursive_item_count,
                      0::BIGINT AS series_season_count,
                      0::BIGINT AS series_episode_count,
                      COUNT(entity.id) FILTER (
                          WHERE NOT EXISTS (
                              SELECT 1
                              FROM user_item_data u
                              WHERE u.data_key = entity.user_data_key
                                AND u.user_id = $2
                                AND u.played = TRUE
                          )
                      )::BIGINT AS unplayed_item_count
               FROM unnest($1::uuid[]) AS target(id)
               LEFT JOIN media_entities entity
                 ON entity.type = 'Episode'
                AND (entity.parent_id = target.id OR entity.season_id = target.id)
                AND {policy_filter}
               GROUP BY target.id"#,
        ))
        .bind(season_ids)
        .bind(user_id)
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .fetch_all(pool)
        .await?;
        for row in rows {
            results.insert(row.item_id, row);
        }
    }

    Ok(results)
}

/// Per-library counts of `(Movie, Series, root_parent_null)` entities for
/// populating root library folder `ChildCount`, filtered by viewer policy.
pub async fn get_library_root_entity_counts(
    pool: &PgPool,
    library_ids: &[Uuid],
    policy: crate::repo::VisibilityPolicy<'_>,
) -> AppResult<HashMap<Uuid, (i64, i64, i64)>> {
    if library_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let normalized_tags = crate::repo::normalize_policy_tags(policy.blocked_tags);
    let policy_filter = crate::repo::policy_filter_sql("entity", "$2", "$3", "$4");
    let rows: Vec<(Uuid, i64, i64, i64)> = sqlx::query_as(trusted_sql!(
        r#"SELECT entity.library_id,
                  COUNT(*) FILTER (WHERE entity.type = 'Movie') AS movie_count,
                  COUNT(*) FILTER (WHERE entity.type = 'Series') AS series_count,
                  COUNT(*) FILTER (WHERE entity.parent_id IS NULL) AS root_count
           FROM media_entities AS entity
           WHERE entity.library_id = ANY($1)
             AND {policy_filter}
           GROUP BY entity.library_id"#,
    ))
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(library_id, movies, series, roots)| (library_id, (movies, series, roots)))
        .collect())
}

/// Emby's Next Up feed for a single explicitly selected series: returns every
/// regular episode after the most recently played regular episode.
#[allow(clippy::too_many_arguments)]
pub async fn get_next_up_for_series(
    pool: &PgPool,
    user_id: Uuid,
    series_id: Uuid,
    visible_library_ids: &[Uuid],
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<(Vec<MediaItemRow>, i32)> {
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let rating_expression = inherited_parental_rating_value_sql("media_items");
    let rows_sql = format!(
        r#"
        WITH latest_watched AS (
            SELECT
                COALESCE(media_items.parent_index_number, 0) * 100000
                + COALESCE(media_items.index_number, 0) AS watched_order
            FROM media_entities media_items
            JOIN user_item_data uid
              ON uid.data_key = media_items.user_data_key
             AND uid.user_id = $1
            WHERE media_items.type = 'Episode'
              AND media_items.series_id = $2
              AND media_items.primary_version_id IS NOT NULL
              AND media_items.library_id = ANY($3)
              AND ($5::text[] IS NULL OR cardinality($5) = 0 OR
                   CASE WHEN $6 THEN linlang_normalized_text_array(media_items.tags) ?| $5
                        ELSE NOT (linlang_normalized_text_array(media_items.tags) ?| $5) END)
              AND uid.played = TRUE
              AND uid.last_played_date IS NOT NULL
              AND COALESCE(media_items.parent_index_number, 0) > 0
            ORDER BY uid.last_played_date DESC,
                     COALESCE(media_items.parent_index_number, 0) * 100000
                         + COALESCE(media_items.index_number, 0) ASC,
                     media_items.primary_version_id ASC
            LIMIT 1
        )
        SELECT {SELECT_COLS}
        FROM media_entities media_items
        JOIN media_versions version ON version.id = media_items.primary_version_id
        CROSS JOIN latest_watched watched
        WHERE media_items.type = 'Episode'
          AND media_items.series_id = $2
          AND media_items.primary_version_id IS NOT NULL
          AND version.library_id = ANY($3)
          AND COALESCE(media_items.parent_index_number, 0) > 0
          AND (
              COALESCE(media_items.parent_index_number, 0) * 100000
              + COALESCE(media_items.index_number, 0)
          ) > watched.watched_order
          AND ($4::INTEGER IS NULL OR ($4::INTEGER >= 0 AND ({rating_expression}) <= $4))
          AND ($5::text[] IS NULL OR cardinality($5) = 0 OR
               CASE WHEN $6 THEN linlang_normalized_text_array(media_items.tags) ?| $5
                    ELSE NOT (linlang_normalized_text_array(media_items.tags) ?| $5) END)
        ORDER BY COALESCE(media_items.parent_index_number, 0) ASC,
                 COALESCE(media_items.index_number, 0) ASC,
                 media_items.sort_name ASC,
                 version.id ASC
        LIMIT $7 OFFSET $8
        "#,
    );
    let safe_limit = limit.max(0);
    let safe_start = start_index.max(0);
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(rows_sql))
        .bind(user_id)
        .bind(series_id)
        .bind(visible_library_ids)
        .bind(rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy_inclusive)
        .bind(safe_limit)
        .bind(safe_start)
        .fetch_all(pool)
        .await?;
    let total = if safe_start == 0 && (rows.len() as i64) < safe_limit {
        rows.len() as i64
    } else {
        let total_sql = format!(
            r#"
            WITH latest_watched AS (
                SELECT
                    COALESCE(media_items.parent_index_number, 0) * 100000
                    + COALESCE(media_items.index_number, 0) AS watched_order
                FROM media_entities media_items
                JOIN user_item_data uid
                  ON uid.data_key = media_items.user_data_key
                 AND uid.user_id = $1
                WHERE media_items.type = 'Episode'
                  AND media_items.series_id = $2
                  AND media_items.primary_version_id IS NOT NULL
                  AND media_items.library_id = ANY($3)
                  AND ($5::text[] IS NULL OR cardinality($5) = 0 OR
                       CASE WHEN $6 THEN linlang_normalized_text_array(media_items.tags) ?| $5
                            ELSE NOT (linlang_normalized_text_array(media_items.tags) ?| $5) END)
                  AND uid.played = TRUE
                  AND uid.last_played_date IS NOT NULL
                  AND COALESCE(media_items.parent_index_number, 0) > 0
                ORDER BY uid.last_played_date DESC,
                         COALESCE(media_items.parent_index_number, 0) * 100000
                             + COALESCE(media_items.index_number, 0) ASC,
                         media_items.primary_version_id ASC
                LIMIT 1
            )
            SELECT COUNT(*)
            FROM media_entities media_items
            JOIN media_versions version ON version.id = media_items.primary_version_id
            CROSS JOIN latest_watched watched
            WHERE media_items.type = 'Episode'
              AND media_items.series_id = $2
              AND media_items.primary_version_id IS NOT NULL
              AND version.library_id = ANY($3)
              AND COALESCE(media_items.parent_index_number, 0) > 0
              AND (
                  COALESCE(media_items.parent_index_number, 0) * 100000
                  + COALESCE(media_items.index_number, 0)
              ) > watched.watched_order
              AND ($4::INTEGER IS NULL OR ($4::INTEGER >= 0 AND ({rating_expression}) <= $4))
              AND ($5::text[] IS NULL OR cardinality($5) = 0 OR
                   CASE WHEN $6 THEN linlang_normalized_text_array(media_items.tags) ?| $5
                        ELSE NOT (linlang_normalized_text_array(media_items.tags) ?| $5) END)
            "#
        );
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(total_sql))
            .bind(user_id)
            .bind(series_id)
            .bind(visible_library_ids)
            .bind(rating_limit)
            .bind(normalized_tags.as_deref())
            .bind(policy_inclusive)
            .fetch_one(pool)
            .await?
    };
    Ok((rows, total.min(i64::from(i32::MAX)) as i32))
}

/// Emby's global Next Up feed: each watched show contributes the single episode
/// immediately following its most recently played regular episode.
#[allow(clippy::too_many_arguments)]
pub async fn get_next_up_global(
    pool: &PgPool,
    user_id: Uuid,
    visible_library_ids: &[Uuid],
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<(Vec<MediaItemRow>, i32)> {
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let rating_expression = inherited_parental_rating_value_sql("m");
    let candidates_cte = format!(
        r#"
        WITH latest_watched AS (
            SELECT DISTINCT ON (COALESCE(series_entity.user_data_key, 'series:' || m.series_id::text))
                COALESCE(series_entity.user_data_key, 'series:' || m.series_id::text) AS series_key,
                COALESCE(m.parent_index_number, 0) * 100000
                    + COALESCE(m.index_number, 0) AS watched_order,
                uid.last_played_date
            FROM media_entities m
            LEFT JOIN media_versions series_version ON series_version.id = m.series_id
            LEFT JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
            JOIN user_item_data uid
              ON uid.data_key = m.user_data_key
             AND uid.user_id = $1
            WHERE m.type = 'Episode'
              AND m.series_id IS NOT NULL
              AND m.primary_version_id IS NOT NULL
              AND m.library_id = ANY($2)
              AND ($4::text[] IS NULL OR cardinality($4) = 0 OR
                   CASE WHEN $5 THEN linlang_normalized_text_array(m.tags) ?| $4
                        ELSE NOT (linlang_normalized_text_array(m.tags) ?| $4) END)
              AND uid.played = TRUE
              AND uid.last_played_date IS NOT NULL
              AND COALESCE(m.parent_index_number, 0) > 0
            ORDER BY COALESCE(series_entity.user_data_key, 'series:' || m.series_id::text),
                     uid.last_played_date DESC,
                     COALESCE(m.parent_index_number, 0) * 100000
                         + COALESCE(m.index_number, 0) ASC,
                     m.primary_version_id ASC
        ),
        candidates AS (
            SELECT DISTINCT ON (latest_watched.series_key)
                version.id AS item_id,
                latest_watched.last_played_date
            FROM media_entities m
            LEFT JOIN media_versions series_version ON series_version.id = m.series_id
            LEFT JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
            JOIN media_versions version ON version.id = m.primary_version_id
            JOIN latest_watched
              ON latest_watched.series_key = COALESCE(series_entity.user_data_key, 'series:' || m.series_id::text)
            WHERE m.type = 'Episode'
              AND m.primary_version_id IS NOT NULL
              AND version.library_id = ANY($2)
              AND COALESCE(m.parent_index_number, 0) > 0
              AND (
                  COALESCE(m.parent_index_number, 0) * 100000
                  + COALESCE(m.index_number, 0)
              ) > latest_watched.watched_order
              AND ($3::INTEGER IS NULL OR ($3::INTEGER >= 0 AND ({rating_expression}) <= $3))
              AND ($4::text[] IS NULL OR cardinality($4) = 0 OR
                   CASE WHEN $5 THEN linlang_normalized_text_array(m.tags) ?| $4
                        ELSE NOT (linlang_normalized_text_array(m.tags) ?| $4) END)
            ORDER BY latest_watched.series_key,
                     COALESCE(m.parent_index_number, 0) * 100000
                         + COALESCE(m.index_number, 0) ASC,
                     m.date_created ASC,
                     m.sort_name ASC,
                     version.id ASC
        )
        "#,
    );
    let safe_limit = limit.max(0);
    let safe_start = start_index.max(0);
    let rows_sql = format!(
        r#"
        {candidates_cte}
        SELECT {SELECT_COLS}
        FROM media_versions version
        JOIN media_entities media_items ON media_items.id = version.entity_id
        JOIN candidates ON candidates.item_id = version.id
        ORDER BY candidates.last_played_date DESC,
                 media_items.sort_name ASC,
                 version.id ASC
        LIMIT $6 OFFSET $7
        "#,
    );
    let rows = sqlx::query_as::<_, MediaItemRow>(sqlx::AssertSqlSafe(rows_sql))
        .bind(user_id)
        .bind(visible_library_ids)
        .bind(rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy_inclusive)
        .bind(safe_limit)
        .bind(safe_start)
        .fetch_all(pool)
        .await?;
    let total = if safe_start == 0 && (rows.len() as i64) < safe_limit {
        rows.len() as i64
    } else {
        let total_sql = format!("{candidates_cte} SELECT COUNT(*) FROM candidates");
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(total_sql))
            .bind(user_id)
            .bind(visible_library_ids)
            .bind(rating_limit)
            .bind(normalized_tags.as_deref())
            .bind(policy_inclusive)
            .fetch_one(pool)
            .await?
    };
    Ok((rows, total.min(i64::from(i32::MAX)) as i32))
}
