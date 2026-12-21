//! Repository for taxonomy items (genres, studios, people, official ratings).

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GenreRow {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub date_modified: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy)]
pub enum TaxonomyKind {
    Genres,
    Studios,
    People,
}

/// Matches items directly under `$parent` (including library-root Movies and
/// Series whose `parent_id` is `NULL` and `library_id = $parent`), or
/// recursively anywhere under that library, series, or season when `$recursive`
/// is true.
fn parent_scope_sql(alias: &str, parent_param: &str, recursive_param: &str) -> String {
    format!(
        "({parent_param}::uuid IS NULL \
          OR {alias}.parent_id = {parent_param} \
          OR ({alias}.parent_id IS NULL AND {alias}.library_id = {parent_param}) \
          OR ({recursive_param}::boolean AND (\
              {alias}.library_id = {parent_param} \
              OR {alias}.series_id = {parent_param} \
              OR {alias}.season_id = {parent_param}\
          )))"
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn list_values(
    pool: &PgPool,
    kind: TaxonomyKind,
    video_item_types: &[&str],
    visible_library_ids: &[Uuid],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
) -> AppResult<Vec<String>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let values_source = match kind {
        TaxonomyKind::People => format!(
            r#"SELECT BTRIM(credit.name) AS taxonomy_name,
                      media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                 FROM person_credits credit
                 JOIN media_entities media_items ON media_items.id = credit.entity_id
                WHERE media_items.type = ANY($1)
                  AND media_items.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                  AND {parent_scope}"#
        ),
        TaxonomyKind::Genres | TaxonomyKind::Studios => {
            let column = match kind {
                TaxonomyKind::Genres => "genres",
                TaxonomyKind::Studios => "studios",
                TaxonomyKind::People => unreachable!("handled above"),
            };
            format!(
                r#"SELECT BTRIM(CASE
                          WHEN jsonb_typeof(value) = 'string' THEN value #>> '{{}}'
                          WHEN jsonb_typeof(value) = 'object' THEN COALESCE(value->>'Name', value->>'name', '')
                          ELSE ''
                        END) AS taxonomy_name,
                      media_items.sort_name, media_items.name, source.ordinality
                 FROM media_entities media_items
                 CROSS JOIN LATERAL jsonb_array_elements(
                     CASE WHEN jsonb_typeof(media_items.{column}) = 'array'
                          THEN media_items.{column} ELSE '[]'::jsonb END
                 ) WITH ORDINALITY AS source(value, ordinality)
                WHERE media_items.type = ANY($1)
                  AND media_items.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                  AND {parent_scope}"#
            )
        }
    };
    let sql = format!(
        r#"WITH values_with_source AS (
               {values_source}
           )
           SELECT DISTINCT ON (LOWER(taxonomy_name)) taxonomy_name
             FROM values_with_source
            WHERE taxonomy_name <> ''
            ORDER BY LOWER(taxonomy_name), sort_name, name, ordinality"#,
    );
    let values: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .fetch_all(pool)
        .await?;
    Ok(values.into_iter().map(|(value,)| value).collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn find_visible_value(
    pool: &PgPool,
    kind: TaxonomyKind,
    visible_library_ids: &[Uuid],
    video_item_types: &[&str],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
    requested_name: &str,
) -> AppResult<Option<(String, DateTime<Utc>)>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let source_sql = match kind {
        TaxonomyKind::People => format!(
            r#"SELECT BTRIM(credit.name), media_items.date_created
              FROM person_credits credit
              JOIN media_entities media_items ON media_items.id = credit.entity_id
             WHERE media_items.library_id = ANY($1)
               AND media_items.type = ANY($2)
               AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
               AND {parent_scope}
               AND LOWER(BTRIM(credit.name)) = LOWER($6)
             ORDER BY media_items.date_created ASC, media_items.sort_name, media_items.name, credit.sort_order
             LIMIT 1"#
        ),
        TaxonomyKind::Genres | TaxonomyKind::Studios => {
            let column = match kind {
                TaxonomyKind::Genres => "genres",
                TaxonomyKind::Studios => "studios",
                TaxonomyKind::People => unreachable!("handled above"),
            };
            format!(
                r#"SELECT BTRIM(CASE WHEN jsonb_typeof(value) = 'string' THEN value #>> '{{}}' WHEN jsonb_typeof(value) = 'object' THEN COALESCE(value->>'Name', value->>'name', '') ELSE '' END), media_items.date_created
              FROM media_entities media_items
              CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN jsonb_typeof(media_items.{column}) = 'array' THEN media_items.{column} ELSE '[]'::jsonb END) WITH ORDINALITY AS source(value, ordinality)
             WHERE media_items.library_id = ANY($1)
               AND media_items.type = ANY($2)
               AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
               AND {parent_scope}
               AND LOWER(BTRIM(CASE WHEN jsonb_typeof(value) = 'string' THEN value #>> '{{}}' WHEN jsonb_typeof(value) = 'object' THEN COALESCE(value->>'Name', value->>'name', '') ELSE '' END)) = LOWER($6)
             ORDER BY media_items.date_created ASC, media_items.sort_name, media_items.name, source.ordinality
             LIMIT 1"#,
            )
        }
    };
    let found = sqlx::query_as::<_, (String, DateTime<Utc>)>(sqlx::AssertSqlSafe(source_sql))
        .bind(visible_library_ids)
        .bind(video_item_types)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(requested_name)
        .fetch_optional(pool)
        .await?;
    Ok(found)
}

pub async fn ensure_genre_rows(
    pool: &PgPool,
    ids: &[Uuid],
    names: &[String],
) -> AppResult<Vec<GenreRow>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query(
        r#"INSERT INTO taxonomy_items (id, item_type, name)
           SELECT source.id, 'Genre', source.name
           FROM unnest($1::uuid[], $2::text[]) AS source(id, name)
           ON CONFLICT DO NOTHING"#,
    )
    .bind(ids)
    .bind(names)
    .execute(pool)
    .await?;

    let rows = sqlx::query_as::<_, GenreRow>(
        r#"SELECT item.id, item.name, item.created_at, item.date_modified
           FROM unnest($1::uuid[], $2::text[]) WITH ORDINALITY AS source(id, name, ordinality)
           JOIN taxonomy_items item ON item.id = source.id
           ORDER BY source.ordinality"#,
    )
    .bind(ids)
    .bind(names)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_genre_name_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<String>> {
    let name =
        sqlx::query_scalar("SELECT name FROM taxonomy_items WHERE item_type = 'Genre' AND id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(name)
}

pub async fn get_genre_names_by_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let names = sqlx::query_scalar(
        "SELECT name FROM taxonomy_items WHERE item_type = 'Genre' AND id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(names)
}

pub async fn clear_genre_auto_primary(pool: &PgPool, id: Uuid) -> AppResult<()> {
    sqlx::query(
        "UPDATE taxonomy_items SET auto_primary_source_key = NULL, date_modified = NOW() WHERE item_type = 'Genre' AND id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn list_person_page(
    pool: &PgPool,
    video_item_types: &[&str],
    visible_library_ids: &[Uuid],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
    search: Option<&str>,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<(Option<String>, i64)>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let order_dir = if descending { "DESC" } else { "ASC" };
    let sql = format!(
        r#"WITH values_with_source AS (
               SELECT BTRIM(credit.name) AS taxonomy_name,
                      media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                 FROM person_credits credit
                 JOIN media_entities media_items ON media_items.id = credit.entity_id
                WHERE media_items.type = ANY($1)
                  AND media_items.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                  AND {parent_scope}
           ), distinct_values AS MATERIALIZED (
               SELECT DISTINCT ON (LOWER(taxonomy_name)) taxonomy_name
                 FROM values_with_source
                WHERE taxonomy_name <> ''
                ORDER BY LOWER(taxonomy_name), sort_name, name, ordinality
           ), filtered_values AS MATERIALIZED (
               SELECT taxonomy_name
                 FROM distinct_values
                WHERE ($6::text IS NULL OR
                       translate(taxonomy_name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
                           LIKE '%' || $6 || '%')
           ), totals AS (
               SELECT COUNT(*)::BIGINT AS total FROM filtered_values
           )
           SELECT value.taxonomy_name, totals.total
             FROM totals
             LEFT JOIN LATERAL (
                 SELECT taxonomy_name
                   FROM filtered_values
                  ORDER BY translate(taxonomy_name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" {order_dir}
                  OFFSET $7 LIMIT $8
             ) value ON TRUE"#
    );
    let rows: Vec<(Option<String>, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(search)
        .bind(start)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn list_official_ratings(
    pool: &PgPool,
    visible_library_ids: &[Uuid],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let sql = format!(
        r#"SELECT DISTINCT official_rating
           FROM media_entities
           WHERE official_rating IS NOT NULL
             AND library_id = ANY($1)
             AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
             AND {parent_scope}
           ORDER BY official_rating"#
    );
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn list_name_prefixes(
    pool: &PgPool,
    visible_library_ids: &[Uuid],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let sql = format!(
        r#"SELECT DISTINCT upper(left(trim(coalesce(sort_name, name)), 1)) AS prefix
           FROM media_entities
           WHERE trim(coalesce(sort_name, name)) <> ''
             AND library_id = ANY($1)
             AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
             AND {parent_scope}
           ORDER BY prefix"#
    );
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[derive(Debug, sqlx::FromRow)]
pub struct DictionaryMediaRow {
    #[sqlx(rename = "type")]
    pub item_type: String,
    pub parent_id: Option<Uuid>,
    pub library_id: Option<Uuid>,
    pub production_year: Option<i32>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub media_streams: serde_json::Value,
    pub tags: serde_json::Value,
}

#[derive(Debug, Clone, Copy)]
pub enum DictionaryProjection {
    Tags,
    Years,
    Full,
}

#[allow(clippy::too_many_arguments)]
pub async fn list_dictionary_media_rows(
    pool: &PgPool,
    projection: DictionaryProjection,
    video_item_types: &[&str],
    visible_library_ids: &[Uuid],
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
) -> AppResult<Vec<DictionaryMediaRow>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("entity", "$4", "$5");
    let sql = match projection {
        DictionaryProjection::Tags => format!(
            r#"SELECT entity.type, entity.parent_id, entity.library_id,
                      NULL::INTEGER AS production_year,
                      NULL::TEXT AS video_codec, NULL::TEXT AS container,
                      '[]'::JSONB AS media_streams, entity.tags
               FROM media_entities entity
               WHERE entity.type = ANY($1)
                 AND entity.library_id = ANY($2)
                 AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                 AND {parent_scope}"#
        ),
        DictionaryProjection::Years => format!(
            r#"SELECT entity.type, entity.parent_id, entity.library_id, entity.production_year,
                      NULL::TEXT AS video_codec, NULL::TEXT AS container,
                      '[]'::JSONB AS media_streams, '[]'::JSONB AS tags
               FROM media_entities entity
               WHERE entity.type = ANY($1)
                 AND entity.library_id = ANY($2)
                 AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                 AND {parent_scope}"#
        ),
        DictionaryProjection::Full => format!(
            r#"SELECT entity.type, entity.parent_id, entity.library_id, entity.production_year,
                      version.video_codec, version.container, version.media_streams, entity.tags
               FROM media_versions version
               JOIN media_entities entity ON entity.id = version.entity_id
               WHERE entity.type = ANY($1)
                 AND entity.library_id = ANY($2)
                 AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                 AND {parent_scope}"#
        ),
    };
    let rows = sqlx::query_as::<_, DictionaryMediaRow>(sqlx::AssertSqlSafe(sql))
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}
