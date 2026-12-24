//! Repository for taxonomy items (genres, studios, people, official ratings).

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct GenreRow {
    pub id: i64,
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

use crate::repo::{normalize_policy_tags, parent_scope_sql, policy_filter_sql};

#[allow(clippy::too_many_arguments)]
pub async fn list_values(
    pool: &PgPool,
    kind: TaxonomyKind,
    video_item_types: &[&str],
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<String>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "media_items",
        "$6",
        "$7",
        "$8",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let values_source = match kind {
        TaxonomyKind::People => format!(
            r#"SELECT BTRIM(credit.name) AS taxonomy_name,
                      media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                 FROM person_credits credit
                 JOIN media_entities media_items ON media_items.id = credit.entity_id
                WHERE media_items.type = ANY($1)
                  AND media_items.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}"#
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
                  AND {parent_scope}
                  AND {policy_filter}"#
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
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(values.into_iter().map(|(value,)| value).collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn find_visible_value(
    pool: &PgPool,
    kind: TaxonomyKind,
    visible_library_ids: &[i64],
    video_item_types: &[&str],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    requested_name: &str,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Option<(String, DateTime<Utc>)>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "media_items",
        "$7",
        "$8",
        "$9",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let source_sql = match kind {
        TaxonomyKind::People => format!(
            r#"SELECT BTRIM(credit.name), media_items.date_created
              FROM person_credits credit
              JOIN media_entities media_items ON media_items.id = credit.entity_id
             WHERE media_items.library_id = ANY($1)
               AND media_items.type = ANY($2)
               AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
               AND {parent_scope}
               AND LOWER(credit.name) = LOWER(BTRIM($6))
               AND {policy_filter}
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
               AND {policy_filter}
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
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_optional(pool)
        .await?;
    Ok(found)
}

pub async fn ensure_genre_rows(pool: &PgPool, names: &[String]) -> AppResult<Vec<GenreRow>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query(
        r#"INSERT INTO taxonomy_items (item_type, name)
           SELECT 'Genre', source.name
           FROM (
               SELECT DISTINCT ON (lower(n)) n AS name
               FROM unnest($1::text[]) WITH ORDINALITY AS t(n, ord)
               ORDER BY lower(n), ord
           ) AS source
           ON CONFLICT (item_type, lower(name)) DO NOTHING"#,
    )
    .bind(names)
    .execute(pool)
    .await?;

    let rows = sqlx::query_as::<_, GenreRow>(
        r#"SELECT item.id, item.name, item.created_at, item.date_modified
           FROM unnest($1::text[]) WITH ORDINALITY AS source(name, ordinality)
           JOIN taxonomy_items item
             ON item.item_type = 'Genre'
            AND lower(item.name) = lower(source.name)
           ORDER BY source.ordinality"#,
    )
    .bind(names)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_genre_by_id(pool: &PgPool, id: i64) -> AppResult<Option<GenreRow>> {
    let row = sqlx::query_as::<_, GenreRow>(
        "SELECT id, name, created_at, date_modified FROM taxonomy_items WHERE item_type = 'Genre' AND id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_genre_names_by_ids(pool: &PgPool, ids: &[i64]) -> AppResult<Vec<String>> {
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

pub async fn clear_genre_auto_primary(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query(
        "UPDATE taxonomy_items SET date_modified = NOW() WHERE item_type = 'Genre' AND id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

use crate::repo::escape_like_substring;

#[allow(clippy::too_many_arguments)]
pub async fn list_person_page(
    pool: &PgPool,
    video_item_types: &[&str],
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    search: Option<&str>,
    enable_chinese_search: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<(Option<String>, i64)>> {
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "media_items",
        "$6",
        "$7",
        "$8",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let order_dir = if descending { "DESC" } else { "ASC" };
    let search = search.map(str::trim).filter(|value| !value.is_empty());
    if let Some(term) = search {
        let raw_lower = term.to_lowercase();
        let search_pattern = escape_like_substring(term);
        let normalized_search = if enable_chinese_search {
            let normalized = emby_core::chinese::normalize_search_query(term);
            (!normalized.is_empty()).then_some(normalized)
        } else {
            None
        };
        let compact_search = if enable_chinese_search {
            let compact = emby_core::chinese::compact_search_query(term);
            (!compact.is_empty() && normalized_search.as_deref() != Some(compact.as_str()))
                .then_some(compact)
        } else {
            None
        };
        let normalized_pattern = normalized_search.as_deref().map(escape_like_substring);
        let compact_pattern = compact_search.as_deref().map(escape_like_substring);
        let include_raw =
            !enable_chinese_search || normalized_search.as_deref() != Some(raw_lower.as_str());

        let mut predicates: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        let mut next_param = 9usize;

        if let (Some(norm), Some(norm_pat)) = (normalized_search, normalized_pattern) {
            predicates.push(format!(
                "(person.search_text <> '' \
                 AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams(${}) \
                 AND person.search_text LIKE ${} ESCAPE '\\')",
                next_param,
                next_param + 1
            ));
            binds.push(norm);
            binds.push(norm_pat);
            next_param += 2;
        }
        if let (Some(compact), Some(compact_pat)) = (compact_search, compact_pattern) {
            predicates.push(format!(
                "(person.search_text <> '' \
                 AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams(${}) \
                 AND person.search_text LIKE ${} ESCAPE '\\')",
                next_param,
                next_param + 1
            ));
            binds.push(compact);
            binds.push(compact_pat);
            next_param += 2;
        }
        if include_raw || predicates.is_empty() {
            predicates.push(format!(
                "(person.search_text <> '' \
                 AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams(${}) \
                 AND person.name ILIKE ${} ESCAPE '\\')",
                next_param,
                next_param + 1
            ));
            binds.push(term.to_string());
            binds.push(search_pattern);
            next_param += 2;
        }
        let matched_people_cte = format!(
            "matched_people AS (\n\
                SELECT person.identity_key\n\
                  FROM people person\n\
                 WHERE {}\n\
             ),",
            predicates.join(" OR ")
        );
        let offset_param = format!("${next_param}");
        let limit_param = format!("${}", next_param + 1);
        let sql = format!(
            r#"WITH {matched_people_cte}
               values_with_source AS (
                   SELECT BTRIM(credit.name) AS taxonomy_name,
                          media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                     FROM matched_people mp
                     JOIN person_credits credit
                       ON credit.identity_key = mp.identity_key
                      AND credit.library_id = ANY($2)
                     JOIN media_entities media_items ON media_items.id = credit.entity_id
                    WHERE media_items.type = ANY($1)
                      AND media_items.library_id = ANY($2)
                      AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                      AND {parent_scope}
                      AND {policy_filter}
                      AND BTRIM(credit.name) <> ''
               ), distinct_values AS MATERIALIZED (
                   SELECT DISTINCT ON (LOWER(taxonomy_name)) taxonomy_name
                     FROM values_with_source
                    ORDER BY LOWER(taxonomy_name), sort_name, name, ordinality
               ), totals AS (
                   SELECT COUNT(*)::BIGINT AS total FROM distinct_values
               )
               SELECT value.taxonomy_name, totals.total
                 FROM totals
                 LEFT JOIN LATERAL (
                     SELECT taxonomy_name
                       FROM distinct_values
                      ORDER BY translate(taxonomy_name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" {order_dir}
                      OFFSET {offset_param} LIMIT {limit_param}
                 ) value ON TRUE"#
        );
        let mut query = sqlx::query_as::<_, (Option<String>, i64)>(sqlx::AssertSqlSafe(sql))
            .bind(video_item_types)
            .bind(visible_library_ids)
            .bind(include_item_types)
            .bind(parent_id)
            .bind(recursive)
            .bind(parental_rating_limit)
            .bind(normalized_tags)
            .bind(policy_inclusive);
        for val in binds {
            query = query.bind(val);
        }
        let rows = query.bind(start).bind(limit).fetch_all(pool).await?;
        return Ok(rows);
    }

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
                  AND {policy_filter}
                  AND BTRIM(credit.name) <> ''
           ), distinct_values AS MATERIALIZED (
               SELECT DISTINCT ON (LOWER(taxonomy_name)) taxonomy_name
                 FROM values_with_source
                ORDER BY LOWER(taxonomy_name), sort_name, name, ordinality
           ), totals AS (
               SELECT COUNT(*)::BIGINT AS total FROM distinct_values
           )
           SELECT value.taxonomy_name, totals.total
             FROM totals
             LEFT JOIN LATERAL (
                 SELECT taxonomy_name
                   FROM distinct_values
                  ORDER BY translate(taxonomy_name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" {order_dir}
                  OFFSET $9 LIMIT $10
             ) value ON TRUE"#
    );
    let rows = sqlx::query_as::<_, (Option<String>, i64)>(sqlx::AssertSqlSafe(sql))
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(start)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub async fn list_official_ratings(
    pool: &PgPool,
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "media_entities",
        "$5",
        "$6",
        "$7",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = format!(
        r#"SELECT DISTINCT official_rating
           FROM media_entities
           WHERE official_rating IS NOT NULL
             AND library_id = ANY($1)
             AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
             AND {parent_scope}
             AND {policy_filter}
           ORDER BY official_rating"#
    );
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub async fn list_name_prefixes(
    pool: &PgPool,
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    use_pinyin_sort: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "media_entities",
        "$5",
        "$6",
        "$7",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = if use_pinyin_sort {
        format!(
            r#"SELECT DISTINCT CASE
                   WHEN upper(left(trim(coalesce(nullif(pinyin_sort_name, ''), nullif(btrim(sort_name), ''), name)), 1)) ~ '^[A-Z]$'
                   THEN upper(left(trim(coalesce(nullif(pinyin_sort_name, ''), nullif(btrim(sort_name), ''), name)), 1))
                   ELSE '#'
               END AS prefix
               FROM media_entities
               WHERE trim(coalesce(nullif(pinyin_sort_name, ''), nullif(btrim(sort_name), ''), name)) <> ''
                 AND library_id = ANY($1)
                 AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
                 AND {parent_scope}
                 AND {policy_filter}
               ORDER BY prefix"#
        )
    } else {
        format!(
            r#"SELECT DISTINCT upper(left(trim(coalesce(sort_name, name)), 1)) AS prefix
               FROM media_entities
               WHERE trim(coalesce(sort_name, name)) <> ''
                 AND library_id = ANY($1)
                 AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
                 AND {parent_scope}
                 AND {policy_filter}
               ORDER BY prefix"#
        )
    };
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[derive(Debug, Clone, Copy)]
pub enum DictionaryKind {
    Tags,
    Years,
    Containers,
    VideoCodecs,
    SubtitleCodecs,
    StreamLanguages,
    ExtendedVideoTypes,
}

/// Push dictionary extraction (`DISTINCT` + JSONB unnesting) down into
/// PostgreSQL so filter-dictionary routes never transfer full-catalog JSONB
/// payloads into application memory.
#[allow(clippy::too_many_arguments)]
pub async fn list_dictionary_values(
    pool: &PgPool,
    kind: DictionaryKind,
    video_item_types: &[&str],
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("entity", "$4", "$5");
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_filter = policy_filter_sql(
        "entity",
        "$6",
        "$7",
        "$8",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = match kind {
        DictionaryKind::Tags => format!(
            r#"SELECT DISTINCT BTRIM(tag.value #>> '{{}}') AS val
                 FROM media_entities entity
                 CROSS JOIN LATERAL jsonb_array_elements(
                     CASE WHEN jsonb_typeof(entity.tags) = 'array'
                          THEN entity.tags ELSE '[]'::jsonb END
                 ) AS tag(value)
                WHERE entity.type = ANY($1)
                  AND entity.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}
                  AND jsonb_typeof(tag.value) = 'string'
                  AND BTRIM(tag.value #>> '{{}}') <> ''"#
        ),
        DictionaryKind::Years => format!(
            r#"SELECT DISTINCT entity.production_year::TEXT AS val
                 FROM media_entities entity
                WHERE entity.type = ANY($1)
                  AND entity.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}
                  AND entity.production_year IS NOT NULL"#
        ),
        DictionaryKind::Containers => format!(
            r#"SELECT DISTINCT BTRIM(part) AS val
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                 CROSS JOIN LATERAL regexp_split_to_table(version.container, '[,;|]') AS part
                WHERE entity.type = ANY($1)
                  AND entity.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}
                  AND version.container IS NOT NULL
                  AND BTRIM(part) <> ''"#
        ),
        DictionaryKind::VideoCodecs => format!(
            r#"WITH scoped AS (
                   SELECT version.video_codec, version.media_streams
                     FROM media_versions version
                     JOIN media_entities entity ON entity.id = version.entity_id
                    WHERE entity.type = ANY($1)
                      AND entity.library_id = ANY($2)
                      AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                      AND {parent_scope}
                      AND {policy_filter}
               )
               SELECT DISTINCT val FROM (
                   SELECT BTRIM(video_codec) AS val
                     FROM scoped
                    WHERE video_codec IS NOT NULL AND BTRIM(video_codec) <> ''
                   UNION
                   SELECT BTRIM(stream.value->>'Codec') AS val
                     FROM scoped
                     CROSS JOIN LATERAL jsonb_array_elements(
                         CASE WHEN jsonb_typeof(scoped.media_streams) = 'array'
                              THEN scoped.media_streams ELSE '[]'::jsonb END
                     ) AS stream(value)
                    WHERE jsonb_typeof(stream.value) = 'object'
                      AND LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'video'
                      AND BTRIM(COALESCE(stream.value->>'Codec', '')) <> ''
               ) AS codecs"#
        ),
        DictionaryKind::SubtitleCodecs => format!(
            r#"SELECT DISTINCT BTRIM(stream.value->>'Codec') AS val
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                 CROSS JOIN LATERAL jsonb_array_elements(
                     CASE WHEN jsonb_typeof(version.media_streams) = 'array'
                          THEN version.media_streams ELSE '[]'::jsonb END
                 ) AS stream(value)
                WHERE entity.type = ANY($1)
                  AND entity.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}
                  AND jsonb_typeof(stream.value) = 'object'
                  AND LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'subtitle'
                  AND BTRIM(COALESCE(stream.value->>'Codec', '')) <> ''"#
        ),
        DictionaryKind::StreamLanguages => format!(
            r#"SELECT DISTINCT BTRIM(stream.value->>'Language') AS val
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                 CROSS JOIN LATERAL jsonb_array_elements(
                     CASE WHEN jsonb_typeof(version.media_streams) = 'array'
                          THEN version.media_streams ELSE '[]'::jsonb END
                 ) AS stream(value)
                WHERE entity.type = ANY($1)
                  AND entity.library_id = ANY($2)
                  AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                  AND {parent_scope}
                  AND {policy_filter}
                  AND jsonb_typeof(stream.value) = 'object'
                  AND BTRIM(COALESCE(stream.value->>'Language', '')) <> ''"#
        ),
        DictionaryKind::ExtendedVideoTypes => format!(
            r#"SELECT DISTINCT val FROM (
                   SELECT COALESCE(
                              NULLIF(BTRIM(stream.value->>'ExtendedVideoType'), ''),
                              NULLIF(BTRIM(stream.value->>'VideoRangeType'), ''),
                              NULLIF(BTRIM(stream.value->>'VideoRange'), '')
                          ) AS val
                     FROM media_versions version
                     JOIN media_entities entity ON entity.id = version.entity_id
                     CROSS JOIN LATERAL jsonb_array_elements(
                         CASE WHEN jsonb_typeof(version.media_streams) = 'array'
                              THEN version.media_streams ELSE '[]'::jsonb END
                     ) AS stream(value)
                    WHERE entity.type = ANY($1)
                      AND entity.library_id = ANY($2)
                      AND ($3::text[] IS NULL OR LOWER(entity.type) = ANY($3))
                      AND {parent_scope}
                      AND {policy_filter}
                      AND jsonb_typeof(stream.value) = 'object'
                      AND LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'video'
               ) AS video_types
               WHERE val IS NOT NULL"#
        ),
    };
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}
