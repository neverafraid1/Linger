//! Repository for taxonomy items (genres, studios, people, official ratings).

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;

use crate::repo::{
    can_use_bigram_index, escape_like_substring, normalize_policy_tags, parent_scope_sql,
    positional_policy_filter, search_patterns,
};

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

fn taxonomy_scope_sql(
    alias: &'static str,
    parent_scope: &str,
    policy_filter: &str,
    entity_ids_param: &str,
) -> String {
    format!(
        "{alias}.type = ANY($1) \
         AND {alias}.library_id = ANY($2) \
         AND ($3::text[] IS NULL OR LOWER({alias}.type) = ANY($3)) \
         AND {parent_scope} \
         AND {policy_filter} \
         AND ({entity_ids_param}::bigint[] IS NULL OR {alias}.id = ANY({entity_ids_param}))"
    )
}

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
    list_values_scoped(
        pool,
        kind,
        video_item_types,
        visible_library_ids,
        include_item_types,
        parent_id,
        recursive,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_values_scoped(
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
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("media_items", 6, policy_tags, policy_inclusive);
    let scope = taxonomy_scope_sql("media_items", &parent_scope, &policy_filter, "$9");
    let values_source = match kind {
        TaxonomyKind::People => format!(
            r#"SELECT BTRIM(credit.name) AS taxonomy_name,
                      media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                 FROM person_credits credit
                 JOIN media_entities media_items ON media_items.id = credit.entity_id
                WHERE {scope}"#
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
                WHERE {scope}"#
            )
        }
    };
    let sql = trusted_sql!(
        r#"WITH values_with_source AS (
               {values_source}
           )
           SELECT DISTINCT ON (LOWER(taxonomy_name)) taxonomy_name
             FROM values_with_source
            WHERE taxonomy_name <> ''
            ORDER BY LOWER(taxonomy_name), sort_name, name, ordinality"#,
    );
    let values: Vec<(String,)> = sqlx::query_as(sql)
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids)
        .fetch_all(pool)
        .await?;
    Ok(values.into_iter().map(|(value,)| value).collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn find_visible_value_scoped(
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
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<Option<(String, DateTime<Utc>)>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(None);
    }
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("media_items", 7, policy_tags, policy_inclusive);
    let source_sql = match kind {
        TaxonomyKind::People => trusted_sql!(
            r#"SELECT taxonomy_name, date_created
              FROM (
                  (SELECT BTRIM(credit.name) AS taxonomy_name,
                          media_items.date_created,
                          media_items.sort_name,
                          media_items.name,
                          credit.sort_order
                     FROM person_credits credit
                     JOIN media_entities media_items ON media_items.id = credit.entity_id
                    WHERE media_items.library_id = ANY($1)
                      AND media_items.type = ANY($2)
                      AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                      AND {parent_scope}
                      AND LOWER(credit.name) = LOWER(BTRIM($6))
                      AND {policy_filter}
                      AND ($10::bigint[] IS NULL OR media_items.id = ANY($10))
                    ORDER BY media_items.date_created ASC, media_items.sort_name, media_items.name, credit.sort_order
                    LIMIT 1)
                  UNION ALL
                  (SELECT BTRIM(matched_person.name) AS taxonomy_name,
                          media_items.date_created,
                          media_items.sort_name,
                          media_items.name,
                          credit.sort_order
                     FROM people matched_person
                     JOIN person_credits credit ON credit.identity_key = matched_person.identity_key
                     JOIN media_entities media_items ON media_items.id = credit.entity_id
                    WHERE LOWER(matched_person.name) = LOWER(BTRIM($6))
                      AND credit.library_id = ANY($1)
                      AND media_items.library_id = ANY($1)
                      AND media_items.type = ANY($2)
                      AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
                      AND {parent_scope}
                      AND {policy_filter}
                      AND ($10::bigint[] IS NULL OR media_items.id = ANY($10))
                    ORDER BY media_items.date_created ASC, media_items.sort_name, media_items.name, credit.sort_order
                    LIMIT 1)
              ) AS matches
             ORDER BY date_created ASC, sort_name, name, sort_order
             LIMIT 1"#
        ),
        TaxonomyKind::Genres | TaxonomyKind::Studios => {
            let column = match kind {
                TaxonomyKind::Genres => "genres",
                TaxonomyKind::Studios => "studios",
                TaxonomyKind::People => unreachable!("handled above"),
            };
            trusted_sql!(
                r#"SELECT BTRIM(CASE WHEN jsonb_typeof(value) = 'string' THEN value #>> '{{}}' WHEN jsonb_typeof(value) = 'object' THEN COALESCE(value->>'Name', value->>'name', '') ELSE '' END), media_items.date_created
              FROM media_entities media_items
              CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN jsonb_typeof(media_items.{column}) = 'array' THEN media_items.{column} ELSE '[]'::jsonb END) WITH ORDINALITY AS source(value, ordinality)
             WHERE media_items.library_id = ANY($1)
               AND media_items.type = ANY($2)
               AND ($3::text[] IS NULL OR LOWER(media_items.type) = ANY($3))
               AND {parent_scope}
               AND LOWER(BTRIM(CASE WHEN jsonb_typeof(value) = 'string' THEN value #>> '{{}}' WHEN jsonb_typeof(value) = 'object' THEN COALESCE(value->>'Name', value->>'name', '') ELSE '' END)) = LOWER($6)
               AND {policy_filter}
               AND ($10::bigint[] IS NULL OR media_items.id = ANY($10))
             ORDER BY media_items.date_created ASC, media_items.sort_name, media_items.name, source.ordinality
             LIMIT 1"#,
            )
        }
    };
    let found = sqlx::query_as::<_, (String, DateTime<Utc>)>(source_sql)
        .bind(visible_library_ids)
        .bind(video_item_types)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(requested_name)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids)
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

const ALL_VIDEO_ITEM_TYPES: &[&str] = &["Movie", "Series", "Season", "Episode", "Video", "Trailer"];

fn covers_all_video_item_types(video_item_types: &[&str]) -> bool {
    ALL_VIDEO_ITEM_TYPES
        .iter()
        .all(|required| video_item_types.contains(required))
}

/// Returns true when the people taxonomy query has no entity-level filters
/// (item type, parent scope, parental rating, tag policy, virtual-library
/// entity scope, or search term) and covers all video entity types.
/// Eligible queries can stream `people` via `people_ascii_sort_name_idx` and
/// check library visibility against `person_credits` without joining
/// `media_entities`.
#[allow(clippy::too_many_arguments)]
pub fn can_use_fast_person_taxonomy(
    video_item_types: &[&str],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    scoped_entity_ids: Option<&[i64]>,
    search: Option<&str>,
) -> bool {
    let has_search = search.map(str::trim).is_some_and(|value| !value.is_empty());
    let has_tags = normalize_policy_tags(policy_tags).is_some();
    include_item_types.is_none()
        && parent_id.is_none()
        && parental_rating_limit.is_none()
        && !has_tags
        && scoped_entity_ids.is_none()
        && !has_search
        && covers_all_video_item_types(video_item_types)
}

/// Single-pass indexed fast path for unfiltered, library-scoped `/Persons`
/// pagination that returns canonical [`crate::repo::people::PersonRow`] records
/// directly without a second `people` query.
///
/// Streams `people` in `people_ascii_sort_name_idx` order (forward for `ASC`,
/// backward for `DESC`), probes `person_credits_identity_library_idx` via an
/// Index Only Scan, terminates as soon as `OFFSET + LIMIT` distinct names are
/// produced, and resolves each page entry to its canonical lowest-`identity_key`
/// visible `people` row via `people_name_ci_idx`.
pub async fn list_person_rows_page_fast(
    pool: &PgPool,
    visible_library_ids: &[i64],
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<crate::repo::people::PersonRow>> {
    let start = start.max(0);
    let limit = limit.max(0);
    if visible_library_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let order_dir = if descending { "DESC" } else { "ASC" };
    let person_cols = crate::repo::people::person_select_cols("person");
    let inner_cols = crate::repo::people::person_select_cols("p3");
    let sql = trusted_sql!(
        r#"WITH page AS MATERIALIZED (
               SELECT DISTINCT ON (
                   translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
               )
                   LOWER(p.name) AS lower_name,
                   translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" AS sort_key,
                   p.identity_key AS page_identity_key
                 FROM people p
                WHERE BTRIM(p.name) <> ''
                  AND EXISTS (
                      SELECT 1
                        FROM person_credits pc
                       WHERE pc.identity_key = p.identity_key
                         AND pc.library_id = ANY($1)
                  )
                  AND (
                      LOWER(p.name) COLLATE "C" = translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
                      OR NOT EXISTS (
                          SELECT 1
                            FROM people p2
                           WHERE LOWER(p2.name) = LOWER(p.name)
                             AND p2.identity_key <> p.identity_key
                             AND (
                                 LOWER(p2.name) COLLATE "C" = translate(p2.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
                                 OR p2.identity_key < p.identity_key
                             )
                             AND EXISTS (
                                 SELECT 1
                                   FROM person_credits pc2
                                  WHERE pc2.identity_key = p2.identity_key
                                    AND pc2.library_id = ANY($1)
                             )
                      )
                  )
                ORDER BY translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" {order_dir},
                         p.identity_key {order_dir}
                OFFSET $2 LIMIT $3
           )
           SELECT {person_cols}
             FROM page
             CROSS JOIN LATERAL (
                 SELECT {inner_cols}
                   FROM people p3
                  WHERE LOWER(p3.name) = page.lower_name
                    AND EXISTS (
                        SELECT 1
                          FROM person_credits pc3
                         WHERE pc3.identity_key = p3.identity_key
                           AND pc3.library_id = ANY($1)
                    )
                  ORDER BY p3.identity_key ASC
                  LIMIT 1
             ) AS person
            ORDER BY page.sort_key {order_dir}, page.page_identity_key {order_dir}"#
    );
    let rows = sqlx::query_as::<_, crate::repo::people::PersonRow>(sql)
        .bind(visible_library_ids)
        .bind(start)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Indexed fast path for unfiltered, library-scoped `/Persons` name pagination.
/// Streams `people` in `people_ascii_sort_name_idx` order (forward for `ASC`,
/// backward for `DESC`), probes `person_credits_identity_library_idx` via an
/// Index Only Scan, and deduplicates case-insensitively while terminating as
/// soon as `OFFSET + LIMIT` distinct names are produced.
pub async fn list_person_page_fast(
    pool: &PgPool,
    visible_library_ids: &[i64],
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<String>> {
    let start = start.max(0);
    let limit = limit.max(0);
    if visible_library_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let order_dir = if descending { "DESC" } else { "ASC" };
    let sql = trusted_sql!(
        r#"SELECT DISTINCT ON (
               translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
           ) BTRIM(p.name) AS taxonomy_name
             FROM people p
            WHERE BTRIM(p.name) <> ''
              AND EXISTS (
                  SELECT 1
                    FROM person_credits pc
                   WHERE pc.identity_key = p.identity_key
                     AND pc.library_id = ANY($1)
              )
              AND (
                  LOWER(p.name) COLLATE "C" = translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
                  OR NOT EXISTS (
                      SELECT 1
                        FROM people p2
                       WHERE LOWER(p2.name) = LOWER(p.name)
                         AND p2.identity_key <> p.identity_key
                         AND (
                             LOWER(p2.name) COLLATE "C" = translate(p2.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C"
                             OR p2.identity_key < p.identity_key
                         )
                         AND EXISTS (
                             SELECT 1
                               FROM person_credits pc2
                              WHERE pc2.identity_key = p2.identity_key
                                AND pc2.library_id = ANY($1)
                         )
                  )
              )
            ORDER BY translate(p.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE "C" {order_dir},
                     p.identity_key {order_dir}
            OFFSET $2 LIMIT $3"#
    );
    let rows: Vec<(String,)> = sqlx::query_as(sql)
        .bind(visible_library_ids)
        .bind(start)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

/// Fast count of distinct case-insensitive visible person names across
/// `visible_library_ids`.
///
/// Reads the pre-aggregated `person_library_set_counts` (~300 rows = 2 pages)
/// whenever `person_count_dirty` is empty (`0.08 ms` cold), and transparently
/// short-circuits to the live `person_library_credits` + covering
/// `people_identity_name_cover_idx` rollup while person mutations are dirty.
pub async fn count_person_taxonomy_fast(
    pool: &PgPool,
    visible_library_ids: &[i64],
) -> AppResult<i64> {
    if visible_library_ids.is_empty() {
        return Ok(0);
    }
    let total: i64 = sqlx::query_scalar(
        r#"SELECT CASE
               WHEN NOT EXISTS (SELECT 1 FROM person_count_dirty LIMIT 1)
               THEN (
                   SELECT COALESCE(SUM(name_count), 0)::BIGINT
                     FROM person_library_set_counts
                    WHERE library_ids && $1
               )
               ELSE (
                   SELECT COUNT(*)::BIGINT
                     FROM (
                         SELECT DISTINCT LOWER(BTRIM(p.name)) COLLATE "C"
                           FROM (
                               SELECT DISTINCT identity_key
                                 FROM person_library_credits
                                WHERE library_id = ANY($1)
                           ) plc
                           JOIN people p ON p.identity_key = plc.identity_key
                          WHERE BTRIM(p.name) <> ''
                     ) AS distinct_names
               )
           END"#,
    )
    .bind(visible_library_ids)
    .fetch_one(pool)
    .await?;
    Ok(total)
}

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
    list_person_page_scoped(
        pool,
        video_item_types,
        visible_library_ids,
        include_item_types,
        parent_id,
        recursive,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
        search,
        enable_chinese_search,
        descending,
        start,
        limit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_person_page_scoped(
    pool: &PgPool,
    video_item_types: &[&str],
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    scoped_entity_ids: Option<&[i64]>,
    search: Option<&str>,
    enable_chinese_search: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<(Option<String>, i64)>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    if can_use_fast_person_taxonomy(
        video_item_types,
        include_item_types,
        parent_id,
        parental_rating_limit,
        policy_tags,
        scoped_entity_ids,
        search,
    ) {
        let names =
            list_person_page_fast(pool, visible_library_ids, descending, start, limit).await?;
        let total = count_person_taxonomy_fast(pool, visible_library_ids).await?;
        if names.is_empty() {
            return Ok(vec![(None, total)]);
        }
        return Ok(names.into_iter().map(|name| (Some(name), total)).collect());
    }
    let parent_scope = parent_scope_sql("media_items", "$4", "$5");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("media_items", 6, policy_tags, policy_inclusive);
    let scope = taxonomy_scope_sql("media_items", &parent_scope, &policy_filter, "$9");
    let order_dir = if descending { "DESC" } else { "ASC" };
    let mut binds = Vec::new();
    let search = search.map(str::trim).filter(|value| !value.is_empty());
    let (matched_people_cte, credit_source) = if let Some(term) = search {
        let patterns: Vec<_> =
            search_patterns(term, enable_chinese_search, escape_like_substring).collect();
        let use_bigram_index = can_use_bigram_index(&patterns);
        let mut predicates = Vec::new();
        for search in patterns {
            let bigram = if use_bigram_index {
                let param = 10 + binds.len();
                binds.push(search.term);
                format!(
                    "linlang_search_bigrams(person.search_text) \
                     @> linlang_search_bigrams(${param}) AND "
                )
            } else {
                String::new()
            };
            let comparison = if search.raw {
                "person.name ILIKE"
            } else {
                "person.search_text LIKE"
            };
            let param = 10 + binds.len();
            predicates.push(format!(
                "(person.search_text <> '' AND {bigram}{comparison} ${param} ESCAPE '\\')"
            ));
            binds.push(search.pattern);
        }
        (
            format!(
                "matched_people AS (SELECT person.identity_key FROM people person WHERE {}),",
                predicates.join(" OR ")
            ),
            "matched_people mp JOIN person_credits credit \
             ON credit.identity_key = mp.identity_key AND credit.library_id = ANY($2)",
        )
    } else {
        (String::new(), "person_credits credit")
    };
    let offset_param = 10 + binds.len();
    let limit_param = offset_param + 1;
    let sql = trusted_sql!(
        r#"WITH {matched_people_cte} values_with_source AS (
               SELECT BTRIM(credit.name) AS taxonomy_name,
                      media_items.sort_name, media_items.name, credit.sort_order + 1 AS ordinality
                 FROM {credit_source}
                 JOIN media_entities media_items ON media_items.id = credit.entity_id
                WHERE {scope}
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
                  OFFSET ${offset_param} LIMIT ${limit_param}
             ) value ON TRUE"#
    );
    let mut query = sqlx::query_as::<_, (Option<String>, i64)>(sql)
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids);
    for value in binds {
        query = query.bind(value);
    }
    Ok(query.bind(start).bind(limit).fetch_all(pool).await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn list_official_ratings_scoped(
    pool: &PgPool,
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("media_entities", 5, policy_tags, policy_inclusive);
    let sql = trusted_sql!(
        r#"SELECT DISTINCT official_rating
           FROM media_entities
           WHERE official_rating IS NOT NULL
             AND library_id = ANY($1)
             AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
             AND {parent_scope}
             AND {policy_filter}
             AND ($8::bigint[] IS NULL OR media_entities.id = ANY($8))
           ORDER BY official_rating"#
    );
    let rows: Vec<String> = sqlx::query_scalar(sql)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids)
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
    list_name_prefixes_scoped(
        pool,
        visible_library_ids,
        include_item_types,
        parent_id,
        recursive,
        use_pinyin_sort,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_name_prefixes_scoped(
    pool: &PgPool,
    visible_library_ids: &[i64],
    include_item_types: Option<&[String]>,
    parent_id: Option<i64>,
    recursive: bool,
    use_pinyin_sort: bool,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("media_entities", "$3", "$4");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("media_entities", 5, policy_tags, policy_inclusive);
    let sql = if use_pinyin_sort {
        trusted_sql!(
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
                 AND ($8::bigint[] IS NULL OR media_entities.id = ANY($8))
               ORDER BY prefix"#
        )
    } else {
        trusted_sql!(
            r#"SELECT DISTINCT upper(left(trim(coalesce(sort_name, name)), 1)) AS prefix
               FROM media_entities
               WHERE trim(coalesce(sort_name, name)) <> ''
                 AND library_id = ANY($1)
                 AND ($2::text[] IS NULL OR LOWER(type) = ANY($2))
                 AND {parent_scope}
                 AND {policy_filter}
                 AND ($8::bigint[] IS NULL OR media_entities.id = ANY($8))
               ORDER BY prefix"#
        )
    };
    let rows: Vec<String> = sqlx::query_scalar(sql)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids)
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
    list_dictionary_values_scoped(
        pool,
        kind,
        video_item_types,
        visible_library_ids,
        include_item_types,
        parent_id,
        recursive,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn list_dictionary_values_scoped(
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
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<Vec<String>> {
    if visible_library_ids.is_empty() || scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let parent_scope = parent_scope_sql("entity", "$4", "$5");
    let (normalized_tags, policy_filter) =
        positional_policy_filter("entity", 6, policy_tags, policy_inclusive);
    let scope = taxonomy_scope_sql("entity", &parent_scope, &policy_filter, "$9");
    let stream_source = || {
        format!(
            r#"FROM media_versions version
               JOIN media_entities entity ON entity.id = version.entity_id
               CROSS JOIN LATERAL jsonb_array_elements(
                   CASE WHEN jsonb_typeof(version.media_streams) = 'array'
                        THEN version.media_streams ELSE '[]'::jsonb END
               ) AS stream(value)
              WHERE {scope}
                AND jsonb_typeof(stream.value) = 'object'"#
        )
    };
    let sql = match kind {
        DictionaryKind::Tags => trusted_sql!(
            r#"SELECT DISTINCT BTRIM(tag.value #>> '{{}}') AS val
                 FROM media_entities entity
                 CROSS JOIN LATERAL jsonb_array_elements(
                     CASE WHEN jsonb_typeof(entity.tags) = 'array'
                          THEN entity.tags ELSE '[]'::jsonb END
                 ) AS tag(value)
                WHERE {scope}
                  AND jsonb_typeof(tag.value) = 'string'
                  AND BTRIM(tag.value #>> '{{}}') <> ''"#
        ),
        DictionaryKind::Years => trusted_sql!(
            r#"SELECT DISTINCT entity.production_year::TEXT AS val
                 FROM media_entities entity
                WHERE {scope}
                  AND entity.production_year IS NOT NULL"#
        ),
        DictionaryKind::Containers => trusted_sql!(
            r#"SELECT DISTINCT BTRIM(part) AS val
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                 CROSS JOIN LATERAL regexp_split_to_table(version.container, '[,;|]') AS part
                WHERE {scope}
                  AND version.container IS NOT NULL
                  AND BTRIM(part) <> ''"#
        ),
        DictionaryKind::VideoCodecs => trusted_sql!(
            r#"WITH scoped AS (
                   SELECT version.video_codec, version.media_streams
                     FROM media_versions version
                     JOIN media_entities entity ON entity.id = version.entity_id
                    WHERE {scope}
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
        DictionaryKind::SubtitleCodecs => trusted_sql!(
            r#"SELECT DISTINCT BTRIM(stream.value->>'Codec') AS val
                 {stream_source}
                  AND LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'subtitle'
                  AND BTRIM(COALESCE(stream.value->>'Codec', '')) <> ''"#,
            stream_source = stream_source(),
        ),
        DictionaryKind::StreamLanguages => trusted_sql!(
            r#"SELECT DISTINCT BTRIM(stream.value->>'Language') AS val
                 {stream_source}
                  AND BTRIM(COALESCE(stream.value->>'Language', '')) <> ''"#,
            stream_source = stream_source(),
        ),
        DictionaryKind::ExtendedVideoTypes => trusted_sql!(
            r#"SELECT DISTINCT val FROM (
                   SELECT COALESCE(
                              NULLIF(BTRIM(stream.value->>'ExtendedVideoType'), ''),
                              NULLIF(BTRIM(stream.value->>'VideoRangeType'), ''),
                              NULLIF(BTRIM(stream.value->>'VideoRange'), '')
                          ) AS val
                     {stream_source}
                      AND LOWER(COALESCE(stream.value->>'Type', stream.value->>'StreamType', '')) = 'video'
               ) AS video_types
               WHERE val IS NOT NULL"#,
            stream_source = stream_source(),
        ),
    };
    let rows: Vec<String> = sqlx::query_scalar(sql)
        .bind(video_item_types)
        .bind(visible_library_ids)
        .bind(include_item_types)
        .bind(parent_id)
        .bind(recursive)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .bind(scoped_entity_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::{ALL_VIDEO_ITEM_TYPES, can_use_fast_person_taxonomy};

    #[test]
    fn fast_person_taxonomy_eligibility_requires_unfiltered_video_scope() {
        assert!(can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        // Whitespace-only search and empty policy tags are equivalent to None.
        let empty_tags = vec!["   ".to_string()];
        assert!(can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            None,
            Some(&empty_tags),
            None,
            Some("   "),
        ));

        let movie_only = vec!["movie".to_string()];
        let tag = vec!["kids".to_string()];
        let entity_ids = vec![42_i64];
        assert!(!can_use_fast_person_taxonomy(
            &["Movie"],
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            Some(&movie_only),
            None,
            None,
            None,
            None,
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            Some(1),
            None,
            None,
            None,
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            Some(13),
            None,
            None,
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            None,
            Some(&tag),
            None,
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            None,
            None,
            Some(&entity_ids),
            None,
        ));
        assert!(!can_use_fast_person_taxonomy(
            ALL_VIDEO_ITEM_TYPES,
            None,
            None,
            None,
            None,
            None,
            Some("tom"),
        ));
    }
}
