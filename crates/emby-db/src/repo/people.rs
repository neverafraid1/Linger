//! Canonical person metadata shared by cast credits in all libraries.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use emby_core::error::{AppError, AppResult};

use crate::repo::{
    VisibilityPolicy, can_use_bigram_index, escape_like_substring, normalize_policy_tags,
    positional_policy_filter, push_normalized_tag_filter, push_parental_rating_filter,
    search_patterns,
};

const PERSON_SELECT: &str = r#"id, identity_key, name, overview, provider_ids, external_urls,
    image_url, image_path, primary_image_tag,
    premiere_date, production_locations,
    metadata_refreshed_at, metadata_refresh_attempted_at,
    date_created, date_modified"#;

pub(crate) fn person_select_cols(alias: &str) -> String {
    format!(
        "{alias}.id, {alias}.identity_key, {alias}.name, {alias}.overview, \
         {alias}.provider_ids, {alias}.external_urls, \
         {alias}.image_url, {alias}.image_path, {alias}.primary_image_tag, \
         {alias}.premiere_date, {alias}.production_locations, \
         {alias}.metadata_refreshed_at, {alias}.metadata_refresh_attempted_at, \
         {alias}.date_created, {alias}.date_modified"
    )
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct PersonRow {
    pub id: i64,
    pub identity_key: String,
    pub name: String,
    pub overview: Option<String>,
    pub provider_ids: Value,
    pub external_urls: Value,
    pub image_url: Option<String>,
    pub image_path: Option<String>,
    pub primary_image_tag: Option<String>,
    pub premiere_date: Option<DateTime<Utc>>,
    pub production_locations: Value,
    pub metadata_refreshed_at: Option<DateTime<Utc>>,
    pub metadata_refresh_attempted_at: Option<DateTime<Utc>>,
    pub date_created: DateTime<Utc>,
    pub date_modified: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct PersonStub {
    pub identity_key: String,
    pub name: String,
    pub provider_ids: Value,
    pub image_url: Option<String>,
}

pub struct PeopleFavoriteFilter<'a> {
    pub entity_ids: Option<&'a [i64]>,
    pub user_id: Uuid,
    pub is_favorite: bool,
    pub include_item_types: Option<&'a [String]>,
    pub parent_id: Option<i64>,
    pub recursive: bool,
}

fn push_people_where(
    qb: &mut QueryBuilder<Postgres>,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    favorite: Option<&PeopleFavoriteFilter<'_>>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) {
    if let Some(fav) = favorite {
        qb.push(if fav.is_favorite {
            " WHERE EXISTS ("
        } else {
            " WHERE NOT EXISTS ("
        });
        qb.push("SELECT 1 FROM user_person_data data WHERE data.user_id = ")
            .push_bind(fav.user_id)
            .push(" AND data.person_id = person.id AND data.is_favorite = TRUE) AND ");
    } else {
        qb.push(" WHERE ");
    }

    qb.push(
        "EXISTS (SELECT 1 FROM person_credits AS credit \
         JOIN media_entities AS entity ON entity.id = credit.entity_id \
         WHERE credit.identity_key = person.identity_key \
           AND credit.library_id = ANY(",
    )
    .push_bind(library_ids.to_vec())
    .push(")");

    if let Some(fav) = favorite {
        if let Some(ids) = fav.entity_ids {
            qb.push(" AND entity.id = ANY(")
                .push_bind(ids.to_vec())
                .push(")");
        }
        if let Some(types) = fav.include_item_types.filter(|t| !t.is_empty()) {
            let lowered: Vec<String> = types.iter().map(|t| t.to_ascii_lowercase()).collect();
            qb.push(" AND LOWER(entity.type) = ANY(")
                .push_bind(lowered)
                .push(")");
        }
        if let Some(parent_id) = fav.parent_id {
            qb.push(" AND (entity.parent_id = ")
                .push_bind(parent_id)
                .push(" OR (entity.parent_id IS NULL AND entity.library_id = ")
                .push_bind(parent_id)
                .push(")");
            if fav.recursive {
                qb.push(" OR entity.library_id = ")
                    .push_bind(parent_id)
                    .push(" OR entity.series_id = ")
                    .push_bind(parent_id)
                    .push(" OR entity.season_id = ")
                    .push_bind(parent_id);
            }
            qb.push(")");
        }
    }

    push_parental_rating_filter(qb, "entity", policy.parental_rating_limit);
    push_normalized_tag_filter(
        qb,
        "entity",
        normalize_policy_tags(policy.blocked_tags),
        policy.tag_blocking_mode_inclusive,
    );
    qb.push(")");

    if let Some(term) = search_term.map(str::trim).filter(|v| !v.is_empty()) {
        let patterns: Vec<_> =
            search_patterns(term, enable_chinese_search, escape_like_substring).collect();
        let use_bigram_index = can_use_bigram_index(&patterns);
        qb.push(" AND (");
        for (index, search) in patterns.into_iter().enumerate() {
            if index > 0 {
                qb.push(" OR ");
            }
            qb.push("(person.search_text <> '' AND ");
            if use_bigram_index {
                qb.push("linlang_search_bigrams(person.search_text) @> linlang_search_bigrams(")
                    .push_bind(search.term)
                    .push(") AND ");
            }
            qb.push(if search.raw {
                "person.name ILIKE "
            } else {
                "person.search_text LIKE "
            })
            .push_bind(search.pattern)
            .push(" ESCAPE '\\')");
        }
        qb.push(")");
    }
}

#[allow(clippy::too_many_arguments)]
async fn query_people_page(
    pool: &PgPool,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    favorite: Option<&PeopleFavoriteFilter<'_>>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    order_by: &str,
    start: i64,
    limit: i64,
) -> AppResult<Vec<PersonRow>> {
    let mut qb =
        QueryBuilder::<Postgres>::new(format!("SELECT {PERSON_SELECT} FROM people AS person"));
    push_people_where(
        &mut qb,
        library_ids,
        policy,
        favorite,
        search_term,
        enable_chinese_search,
    );
    qb.push(" ORDER BY ")
        .push(order_by)
        .push(" OFFSET ")
        .push_bind(start.max(0))
        .push(" LIMIT ")
        .push_bind(limit.max(0));
    Ok(qb.build_query_as::<PersonRow>().fetch_all(pool).await?)
}

async fn query_people_count(
    pool: &PgPool,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    favorite: Option<&PeopleFavoriteFilter<'_>>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> AppResult<i64> {
    if library_ids.is_empty() {
        return Ok(0);
    }
    let has_search = search_term.map(str::trim).is_some_and(|v| !v.is_empty());
    let has_policy = policy.parental_rating_limit.is_some()
        || normalize_policy_tags(policy.blocked_tags).is_some();
    if favorite.is_none() && !has_search && !has_policy {
        return Ok(sqlx::query_scalar(
            r#"SELECT CASE
                   WHEN NOT EXISTS (SELECT 1 FROM person_count_dirty LIMIT 1)
                   THEN (
                       SELECT COALESCE(SUM(identity_count), 0)::BIGINT
                         FROM person_library_set_counts
                        WHERE library_ids && $1
                   )
                   ELSE (
                       SELECT COUNT(*)::BIGINT
                         FROM (
                             SELECT DISTINCT identity_key
                               FROM person_library_credits
                              WHERE library_id = ANY($1)
                         ) plc
                         JOIN people p ON p.identity_key = plc.identity_key
                   )
               END"#,
        )
        .bind(library_ids)
        .fetch_one(pool)
        .await?);
    }
    let mut qb = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM people AS person");
    push_people_where(
        &mut qb,
        library_ids,
        policy,
        favorite,
        search_term,
        enable_chinese_search,
    );
    Ok(qb.build_query_scalar().fetch_one(pool).await?)
}

fn standard_people_order(sort_by_date_created: bool, descending: bool) -> &'static str {
    match (sort_by_date_created, descending) {
        (true, true) => "person.date_created DESC, lower(person.name), person.identity_key",
        (true, false) => "person.date_created, lower(person.name), person.identity_key",
        (false, true) => "lower(person.name) DESC, person.identity_key DESC",
        (false, false) => "lower(person.name), person.identity_key",
    }
}

/// Query a page and optionally count it with the exact same scope.
#[allow(clippy::too_many_arguments)]
pub async fn people_page(
    pool: &PgPool,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    favorite: Option<&PeopleFavoriteFilter<'_>>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    sort_by_date_created: bool,
    descending: bool,
    mixed: bool,
    start: i64,
    limit: i64,
    include_total_count: bool,
) -> AppResult<(Vec<PersonRow>, i64)> {
    if library_ids.is_empty()
        || favorite
            .and_then(|f| f.entity_ids)
            .is_some_and(<[i64]>::is_empty)
    {
        return Ok((Vec::new(), 0));
    }
    let rows = if limit <= 0 {
        Vec::new()
    } else {
        let mixed_order;
        let order = if mixed && favorite.is_none() {
            mixed_order = mixed_people_order(sort_by_date_created, descending);
            &mixed_order[..]
        } else {
            standard_people_order(sort_by_date_created, descending)
        };
        query_people_page(
            pool,
            library_ids,
            policy,
            favorite,
            search_term,
            enable_chinese_search,
            order,
            start,
            limit,
        )
        .await?
    };
    let total = if include_total_count {
        query_people_count(
            pool,
            library_ids,
            policy,
            favorite,
            search_term,
            enable_chinese_search,
        )
        .await?
    } else {
        0
    };
    Ok((rows, total))
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    person_id: i64,
    is_favorite: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_person_data (user_id, person_id, is_favorite)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, person_id) DO UPDATE SET is_favorite = EXCLUDED.is_favorite"#,
    )
    .bind(user_id)
    .bind(person_id)
    .bind(is_favorite)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn is_favorite(pool: &PgPool, user_id: Uuid, person_id: i64) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM user_person_data WHERE user_id = $1 AND person_id = $2 AND is_favorite = TRUE)",
    )
    .bind(user_id)
    .bind(person_id)
    .fetch_one(pool)
    .await?)
}

/// Load favourite state for a displayed page of person IDs in one indexed query.
/// The API must not issue one favourite lookup per actor card.
pub async fn favorite_ids(
    pool: &PgPool,
    user_id: Uuid,
    person_ids: &[i64],
) -> AppResult<HashSet<i64>> {
    if person_ids.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(sqlx::query_scalar(
        r#"SELECT person_id
           FROM user_person_data
          WHERE user_id = $1
            AND is_favorite = TRUE
            AND person_id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(person_ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect())
}

/// Upsert every credit stub for one title in bounded batches, then load the
/// canonical rows in one query. Deduplicates by `identity_key` and sorts
/// deterministically before batching so duplicate actor entries in one batch
/// cannot fail with SQLSTATE 21000 and concurrent scrapes acquire row locks in
/// a uniform total order.
pub async fn upsert_stubs(pool: &PgPool, stubs: &[PersonStub]) -> AppResult<Vec<PersonRow>> {
    if stubs.is_empty() {
        return Ok(Vec::new());
    }

    let mut deduped: std::collections::BTreeMap<&str, PersonStub> =
        std::collections::BTreeMap::new();
    for stub in stubs {
        deduped
            .entry(stub.identity_key.as_str())
            .and_modify(|existing| {
                if existing.name.trim().is_empty() && !stub.name.trim().is_empty() {
                    existing.name = stub.name.clone();
                }
                if existing.image_url.is_none() && stub.image_url.is_some() {
                    existing.image_url = stub.image_url.clone();
                }
                if let Some(incoming_obj) = stub.provider_ids.as_object() {
                    if !existing.provider_ids.is_object() {
                        existing.provider_ids = Value::Object(serde_json::Map::new());
                    }
                    if let Some(existing_obj) = existing.provider_ids.as_object_mut() {
                        for (k, v) in incoming_obj {
                            existing_obj.insert(k.clone(), v.clone());
                        }
                    }
                }
            })
            .or_insert_with(|| stub.clone());
    }
    let ordered: Vec<PersonStub> = deduped.into_values().collect();

    for chunk in ordered.chunks(1_000) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO people (identity_key, name, provider_ids, image_url, search_text) ",
        );
        query.push_values(chunk, |mut row, stub| {
            let trimmed_name = stub.name.trim();
            let search_text = crate::repo::search_index::person_search_text(trimmed_name);
            row.push_bind(&stub.identity_key)
                .push_bind(trimmed_name)
                .push_bind(&stub.provider_ids)
                .push_bind(&stub.image_url)
                .push_bind(search_text);
        });
        query.push(
            r#" ON CONFLICT (identity_key) DO UPDATE SET
                    name = CASE
                        WHEN BTRIM(people.name) = '' THEN EXCLUDED.name
                        ELSE people.name
                    END,
                    search_text = CASE
                        WHEN BTRIM(people.name) = '' OR people.search_text = '' THEN EXCLUDED.search_text
                        ELSE people.search_text
                    END,
                    provider_ids = people.provider_ids || EXCLUDED.provider_ids,
                    image_url = COALESCE(people.image_url, EXCLUDED.image_url),
                    date_modified = NOW()
                WHERE (BTRIM(people.name) = '' AND BTRIM(EXCLUDED.name) <> '')
                   OR people.search_text = ''
                   OR people.provider_ids IS DISTINCT FROM people.provider_ids || EXCLUDED.provider_ids
                   OR (people.image_url IS NULL AND EXCLUDED.image_url IS NOT NULL)"#,
        );
        query.build().execute(pool).await?;
    }

    let identity_keys = ordered
        .iter()
        .map(|stub| stub.identity_key.clone())
        .collect::<Vec<_>>();
    Ok(sqlx::query_as(trusted_sql!(
        "SELECT {PERSON_SELECT} FROM people WHERE identity_key = ANY($1)"
    ))
    .bind(identity_keys)
    .fetch_all(pool)
    .await?)
}

pub async fn get_by_identity(pool: &PgPool, identity_key: &str) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        "SELECT {PERSON_SELECT} FROM people WHERE identity_key = $1"
    ))
    .bind(identity_key)
    .fetch_optional(pool)
    .await?)
}

fn visible_person_credit_sql(policy_filter: &str) -> String {
    format!(
        r#"EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($2)
                  AND {policy_filter}
           )"#
    )
}

pub async fn get_by_identity_in_libraries(
    pool: &PgPool,
    identity_key: &str,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        3,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    let visible_credit = visible_person_credit_sql(&policy_filter);
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.identity_key = $1
             AND {visible_credit}
           LIMIT 1"#,
    ))
    .bind(identity_key)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_optional(pool)
    .await?)
}

pub async fn get_by_name_in_libraries(
    pool: &PgPool,
    name: &str,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        3,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    let visible_credit = visible_person_credit_sql(&policy_filter);
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE lower(person.name) = lower($1)
             AND {visible_credit}
           ORDER BY person.identity_key
           LIMIT 1"#,
    ))
    .bind(name)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_optional(pool)
    .await?)
}

fn dedup_lower_person_names(names: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(names.len());
    let mut lower_names = Vec::with_capacity(names.len());
    for name in names {
        let lowered = name.to_lowercase();
        if !lowered.is_empty() && seen.insert(lowered.clone()) {
            lower_names.push(lowered);
        }
    }
    lower_names
}

/// Fetch one visible stored person for each requested display name. The
/// identity-key tie break matches [`get_by_name_in_libraries`] while driving
/// `people_name_ci_idx` + `person_credits_identity_library_idx` via
/// `UNNEST` + `CROSS JOIN LATERAL` so PostgreSQL 18 probes one B-tree entry per
/// name instead of overestimating `LOWER(name) = ANY($1)` into a parallel full
/// scan of `person_credits` and `media_entities`.
pub async fn get_by_names_in_libraries(
    pool: &PgPool,
    names: &[String],
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    if names.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let lower_names = dedup_lower_person_names(names);
    if lower_names.is_empty() {
        return Ok(Vec::new());
    }

    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let has_entity_policy = policy.parental_rating_limit.is_some() || normalized_tags.is_some();
    let person_cols = person_select_cols("person");
    let inner_cols = person_select_cols("p");

    if !has_entity_policy {
        return Ok(sqlx::query_as(trusted_sql!(
            r#"SELECT {person_cols}
                 FROM UNNEST($1::text[]) AS req(lower_name)
                 CROSS JOIN LATERAL (
                     SELECT {inner_cols}
                       FROM people AS p
                      WHERE LOWER(p.name) = req.lower_name
                        AND EXISTS (
                            SELECT 1
                              FROM person_credits AS credit
                             WHERE credit.identity_key = p.identity_key
                               AND credit.library_id = ANY($2)
                        )
                      ORDER BY p.identity_key ASC
                      LIMIT 1
                 ) AS person"#,
        ))
        .bind(lower_names)
        .bind(library_ids)
        .fetch_all(pool)
        .await?);
    }

    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        3,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {person_cols}
             FROM UNNEST($1::text[]) AS req(lower_name)
             CROSS JOIN LATERAL (
                 SELECT {inner_cols}
                   FROM people AS p
                  WHERE LOWER(p.name) = req.lower_name
                    AND EXISTS (
                        SELECT 1
                          FROM person_credits AS credit
                          JOIN media_entities AS entity ON entity.id = credit.entity_id
                         WHERE credit.identity_key = p.identity_key
                           AND credit.library_id = ANY($2)
                           AND {policy_filter}
                    )
                  ORDER BY p.identity_key ASC
                  LIMIT 1
             ) AS person"#,
    ))
    .bind(lower_names)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

pub async fn list_in_libraries(
    pool: &PgPool,
    library_ids: Option<&[i64]>,
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        2,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND ($1::bigint[] IS NULL OR credit.library_id = ANY($1))
                  AND {policy_filter}
           )
           ORDER BY lower(person.name), person.identity_key"#,
    ))
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

/// Returns one client-facing page of people. Separates search vs non-search SQL
/// shapes so prepared statements always preserve GIN bigram / B-tree plans.
#[allow(clippy::too_many_arguments)]
pub async fn list_page_in_libraries(
    pool: &PgPool,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    sort_by_date_created: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<PersonRow>> {
    query_people_page(
        pool,
        library_ids,
        policy,
        None,
        search_term,
        enable_chinese_search,
        standard_people_order(sort_by_date_created, descending),
        start,
        limit,
    )
    .await
}

fn mixed_people_order(sort_by_date_created: bool, descending: bool) -> String {
    let direction = if descending { "DESC" } else { "ASC" };
    let ascii_sort_name = "translate(person.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE \"C\"";
    if sort_by_date_created {
        format!(
            "person.date_created {direction}, {ascii_sort_name} {direction}, person.identity_key {direction}"
        )
    } else {
        format!("{ascii_sort_name} {direction}, person.identity_key {direction}")
    }
}

/// Resolves a person only when at least one visible library contains a
/// policy-visible relational credit for it.
pub async fn get_by_id_in_libraries(
    pool: &PgPool,
    id: i64,
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        3,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    let visible_credit = visible_person_credit_sql(&policy_filter);
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.id = $1
             AND {visible_credit}
           LIMIT 1"#,
    ))
    .bind(id)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_optional(pool)
    .await?)
}

/// Resolves a set of client-facing person IDs within the caller's visible
/// libraries and visibility policy. This is the batched counterpart of
/// [`get_by_id_in_libraries`] for `/Items?Ids=` virtual-person entries.
pub async fn get_by_ids_in_libraries(
    pool: &PgPool,
    ids: &[i64],
    library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    if ids.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let (normalized_tags, policy_filter) = positional_policy_filter(
        "entity",
        3,
        policy.blocked_tags,
        policy.tag_blocking_mode_inclusive,
    );
    let visible_credit = visible_person_credit_sql(&policy_filter);
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.id = ANY($1)
             AND {visible_credit}
           ORDER BY person.id"#,
    ))
    .bind(ids)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

/// Resolve the public IDs in an administrator's item edit in one round trip.
pub async fn identity_keys_by_ids(pool: &PgPool, ids: &[i64]) -> AppResult<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, identity_key FROM people WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

const PERSON_CREDIT_PROJECTION_AGG_SQL: &str = r#"COALESCE(
    jsonb_agg(
        CASE
            WHEN person.id IS NULL THEN
                credit.value - 'PublicId' - 'PrimaryImageTag'
            ELSE
                CASE
                    WHEN person.primary_image_tag IS NULL THEN
                        jsonb_set(
                            credit.value - 'PrimaryImageTag',
                            '{PublicId}',
                            to_jsonb(person.id::text),
                            true
                        )
                    ELSE
                        jsonb_set(
                            jsonb_set(
                                credit.value,
                                '{PublicId}',
                                to_jsonb(person.id::text),
                                true
                            ),
                            '{PrimaryImageTag}',
                            to_jsonb(person.primary_image_tag),
                            true
                        )
                END
        END
        ORDER BY credit.ordinality
    ),
    '[]'::jsonb
)"#;

/// Rebuilds the denormalized client projection for one media entity. `Id`
/// remains the canonical identity key used by `person_credits`; `PublicId`
/// and `PrimaryImageTag` are read caches that can be regenerated from
/// `people`.
pub async fn cache_item_person_projection(pool: &PgPool, item_id: i64) -> AppResult<()> {
    for _ in 0..4 {
        let conflicted: bool = sqlx::query_scalar(trusted_sql!(
            r#"WITH target AS MATERIALIZED (
               SELECT entity.id,
                      entity.people AS old_people,
                      (
                          SELECT {PERSON_CREDIT_PROJECTION_AGG_SQL}
                          FROM jsonb_array_elements(
                              CASE
                                  WHEN jsonb_typeof(entity.people) = 'array' THEN entity.people
                                  ELSE '[]'::jsonb
                              END
                          ) WITH ORDINALITY AS credit(value, ordinality)
                          LEFT JOIN people AS person
                            ON person.identity_key = BTRIM(credit.value->>'Id')
                      ) AS new_people
               FROM media_entities AS entity
               WHERE entity.id = (
                   SELECT version.entity_id
                   FROM media_versions AS version
                   WHERE version.id = $1
               )
           ), updated AS (
               UPDATE media_entities AS entity
               SET people = target.new_people
               FROM target
               WHERE entity.id = target.id
                 AND entity.people IS NOT DISTINCT FROM target.old_people
                 AND target.old_people IS DISTINCT FROM target.new_people
               RETURNING entity.id
           )
           SELECT EXISTS (
               SELECT 1 FROM target
               WHERE old_people IS DISTINCT FROM new_people
           ) AND NOT EXISTS (SELECT 1 FROM updated)"#
        ))
        .bind(item_id)
        .fetch_one(pool)
        .await?;
        if !conflicted {
            return Ok(());
        }
    }
    Err(AppError::InternalError(
        "Cast changed repeatedly while refreshing person credits".into(),
    ))
}

/// Materializes any missing canonical person rows for one item's credits and
/// refreshes its projection cache. This is used by the administrator metadata
/// editor, whose People payload may introduce identities outside a scrape.
pub async fn materialize_item_credits(pool: &PgPool, item_id: i64) -> AppResult<()> {
    let inserted: Vec<(i64, String)> = sqlx::query_as(
        r#"INSERT INTO people (identity_key, name, provider_ids, image_url)
           SELECT DISTINCT ON (BTRIM(credit.value->>'Id'))
                  BTRIM(credit.value->>'Id'),
                  BTRIM(credit.value->>'Name'),
                  CASE
                      WHEN jsonb_typeof(credit.value->'ProviderIds') = 'object'
                      THEN credit.value->'ProviderIds'
                      ELSE '{}'::jsonb
                  END,
                  NULLIF(BTRIM(credit.value->>'ImageUrl'), '')
           FROM media_versions AS version
           JOIN media_entities AS entity ON entity.id = version.entity_id
           CROSS JOIN LATERAL jsonb_array_elements(
               CASE WHEN jsonb_typeof(entity.people) = 'array'
                    THEN entity.people ELSE '[]'::jsonb END
           ) AS credit(value)
           WHERE version.id = $1
             AND NULLIF(BTRIM(credit.value->>'Id'), '') IS NOT NULL
             AND NULLIF(BTRIM(credit.value->>'Name'), '') IS NOT NULL
           ORDER BY BTRIM(credit.value->>'Id')
           ON CONFLICT (identity_key) DO NOTHING
           RETURNING id, name"#,
    )
    .bind(item_id)
    .fetch_all(pool)
    .await?;
    if !inserted.is_empty() {
        let ids: Vec<i64> = inserted.iter().map(|(id, _)| *id).collect();
        let search_texts: Vec<String> = inserted
            .iter()
            .map(|(_, name)| crate::repo::search_index::person_search_text(name))
            .collect();
        sqlx::query(
            r#"UPDATE people AS target
               SET search_text = updates.search_text
               FROM UNNEST($1::bigint[], $2::text[]) AS updates(id, search_text)
               WHERE target.id = updates.id"#,
        )
        .bind(&ids)
        .bind(&search_texts)
        .execute(pool)
        .await?;
    }
    cache_item_person_projection(pool, item_id).await
}

/// Creates canonical person stubs for credits written before person metadata
/// was materialized and repairs any entity credit arrays missing `PublicId`.
/// The completion marker keeps normal server starts from repeatedly scanning a
/// catalogue that may contain hundreds of thousands of titles.
pub async fn backfill_people_from_entity_credits(pool: &PgPool) -> AppResult<u64> {
    const COMPLETION_SETTING: &str = "people_credit_backfill_v3";

    if super::settings::get(pool, COMPLETION_SETTING)
        .await?
        .as_deref()
        == Some("complete")
    {
        return Ok(0);
    }

    #[derive(sqlx::FromRow)]
    struct MissingPerson {
        identity_key: String,
        name: String,
    }

    let missing: Vec<MissingPerson> = sqlx::query_as(
        r#"SELECT DISTINCT ON (credit.identity_key)
                  credit.identity_key,
                  BTRIM(credit.name) AS name
           FROM person_credits AS credit
           LEFT JOIN people AS existing ON existing.identity_key = credit.identity_key
           WHERE existing.identity_key IS NULL
             AND NULLIF(BTRIM(credit.identity_key), '') IS NOT NULL
             AND NULLIF(BTRIM(credit.name), '') IS NOT NULL
           ORDER BY credit.identity_key, credit.library_id, credit.entity_id"#,
    )
    .fetch_all(pool)
    .await?;

    let mut inserted = 0;
    for chunk in missing.chunks(1_000) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO people (identity_key, name, provider_ids, image_url, search_text) ",
        );
        query.push_values(chunk, |mut row, person| {
            let search_text = crate::repo::search_index::person_search_text(&person.name);
            row.push_bind(&person.identity_key)
                .push_bind(&person.name)
                .push_bind(serde_json::json!({}))
                .push_bind(Option::<String>::None)
                .push_bind(search_text);
        });
        query.push(" ON CONFLICT (identity_key) DO NOTHING");
        inserted += query.build().execute(pool).await?.rows_affected();
    }

    // Backfill `PublicId` / `PrimaryImageTag` on any entity credits whose
    // denormalized cache predated the `people` rows.
    sqlx::query(trusted_sql!(
        r#"UPDATE media_entities AS entity
           SET people = (
               SELECT {PERSON_CREDIT_PROJECTION_AGG_SQL}
               FROM jsonb_array_elements(entity.people) WITH ORDINALITY AS credit(value, ordinality)
               LEFT JOIN people AS person
                 ON person.identity_key = BTRIM(credit.value->>'Id')
           )
           WHERE jsonb_typeof(entity.people) = 'array'
             AND jsonb_array_length(entity.people) > 0
             AND EXISTS (
                 SELECT 1
                 FROM jsonb_array_elements(entity.people) AS credit(value)
                 JOIN people AS person
                   ON person.identity_key = BTRIM(credit.value->>'Id')
                 WHERE NULLIF(BTRIM(credit.value->>'PublicId'), '') IS NULL
             )"#
    ))
    .execute(pool)
    .await?;

    super::settings::set(pool, COMPLETION_SETTING, "complete").await?;
    Ok(inserted)
}

#[derive(Debug, Default, sqlx::FromRow)]
pub struct PortraitSnapshot {
    pub identity_key: String,
    image_path: Option<String>,
    image_url: Option<String>,
    primary_image_tag: Option<String>,
}

/// Atomically reserve missing or stale remote lookups in one batch. Concurrent
/// title scrapes see no row returned and reuse the metadata written by the
/// winner. Failed lookups are retried after one hour; complete profiles refresh
/// after thirty days without re-scraping every repeated cast credit.
pub async fn claim_metadata_refreshes(
    pool: &PgPool,
    identity_keys: &[String],
) -> AppResult<Vec<PortraitSnapshot>> {
    if identity_keys.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"UPDATE people
           SET metadata_refresh_attempted_at = NOW(), date_modified = NOW()
           WHERE identity_key = ANY($1)
             AND (
                 (metadata_refreshed_at IS NULL
                  AND (metadata_refresh_attempted_at IS NULL
                       OR metadata_refresh_attempted_at < NOW() - INTERVAL '1 hour'))
                 OR metadata_refreshed_at < NOW() - INTERVAL '30 days'
             )
           RETURNING identity_key, image_path, image_url, primary_image_tag"#,
    )
    .bind(identity_keys)
    .fetch_all(pool)
    .await?)
}

/// Imports without a prior refresh claim can fill an empty portrait only.
#[allow(clippy::too_many_arguments)]
pub async fn complete_metadata_refresh(
    pool: &PgPool,
    identity_key: &str,
    name: &str,
    overview: Option<&str>,
    provider_ids: &Value,
    external_urls: &Value,
    premiere_date: Option<DateTime<Utc>>,
    production_locations: &Value,
    image_url: Option<&str>,
    image_path: Option<&str>,
    primary_image_tag: Option<&str>,
) -> AppResult<()> {
    let empty = PortraitSnapshot {
        identity_key: identity_key.to_owned(),
        ..Default::default()
    };
    let refresh = PersonMetadataRefresh {
        name,
        overview,
        provider_ids,
        external_urls,
        premiere_date,
        production_locations,
        image_url,
        image_path,
        primary_image_tag,
    };
    complete_claimed_metadata_refresh(pool, &empty, refresh).await
}

pub struct PersonMetadataRefresh<'a> {
    pub name: &'a str,
    pub overview: Option<&'a str>,
    pub provider_ids: &'a Value,
    pub external_urls: &'a Value,
    pub premiere_date: Option<DateTime<Utc>>,
    pub production_locations: &'a Value,
    pub image_url: Option<&'a str>,
    pub image_path: Option<&'a str>,
    pub primary_image_tag: Option<&'a str>,
}

/// Recheck the observed portrait under the row lock. An upload during the
/// network request supersedes the artwork but leaves profile edits independent.
pub async fn complete_claimed_metadata_refresh(
    pool: &PgPool,
    observed: &PortraitSnapshot,
    refresh: PersonMetadataRefresh<'_>,
) -> AppResult<()> {
    let trimmed_name = refresh.name.trim();
    let search_text = crate::repo::search_index::person_search_text(trimmed_name);
    sqlx::query(
        r#"WITH locked AS (
               SELECT id, (image_path IS NOT DISTINCT FROM $12
                       AND image_url IS NOT DISTINCT FROM $13
                       AND primary_image_tag IS NOT DISTINCT FROM $14) AS portrait_unchanged
               FROM people WHERE identity_key = $1 FOR UPDATE
           )
           UPDATE people SET
               name = $2,
               search_text = $11,
               overview = $3,
               provider_ids = people.provider_ids || $4,
               external_urls = $5,
               premiere_date = COALESCE($6, people.premiere_date),
               production_locations = CASE
                   WHEN jsonb_typeof($7) = 'array' AND jsonb_array_length($7) > 0 THEN $7
                   ELSE people.production_locations
               END,
               image_url = CASE WHEN locked.portrait_unchanged
                   THEN COALESCE($8, people.image_url) ELSE people.image_url END,
               image_path = CASE WHEN locked.portrait_unchanged
                   THEN COALESCE($9, people.image_path) ELSE people.image_path END,
               primary_image_tag = CASE WHEN locked.portrait_unchanged
                   THEN COALESCE($10, people.primary_image_tag) ELSE people.primary_image_tag END,
               metadata_refreshed_at = NOW(),
               date_modified = NOW()
           FROM locked WHERE people.id = locked.id"#,
    )
    .bind(&observed.identity_key)
    .bind(trimmed_name)
    .bind(refresh.overview)
    .bind(refresh.provider_ids)
    .bind(refresh.external_urls)
    .bind(refresh.premiere_date)
    .bind(refresh.production_locations)
    .bind(refresh.image_url)
    .bind(refresh.image_path)
    .bind(refresh.primary_image_tag)
    .bind(&search_text)
    .bind(&observed.image_path)
    .bind(&observed.image_url)
    .bind(&observed.primary_image_tag)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clear a stale local image reference only if it still points at the path
/// that was found missing. This avoids erasing an image replaced by another
/// concurrent metadata refresh.
pub async fn clear_missing_local_image(
    pool: &PgPool,
    identity_key: &str,
    missing_path: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE people
           SET image_path = NULL, primary_image_tag = NULL, date_modified = NOW()
           WHERE identity_key = $1 AND image_path = $2"#,
    )
    .bind(identity_key)
    .bind(missing_path)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        "SELECT {PERSON_SELECT} FROM people WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionalLocalImageUpdate {
    Updated(Option<String>),
    Stale,
}

/// Publish a downloaded image only while the source and portrait still match
/// the snapshot taken before the download.
pub async fn set_local_image_if_unchanged(
    pool: &PgPool,
    identity_key: &str,
    expected_image_path: Option<&str>,
    expected_image_url: Option<&str>,
    expected_primary_image_tag: Option<&str>,
    image_path: &str,
    primary_image_tag: &str,
) -> AppResult<ConditionalLocalImageUpdate> {
    let mut tx = pool.begin().await?;
    let previous = sqlx::query_scalar::<_, Option<String>>(
        r#"WITH locked AS (
               SELECT id, image_path, image_url, primary_image_tag
               FROM people WHERE identity_key = $1 FOR UPDATE
           )
           UPDATE people AS person
           SET image_path = $5, primary_image_tag = $6, date_modified = NOW()
           FROM locked
           WHERE person.id = locked.id
             AND locked.image_path IS NOT DISTINCT FROM $2
             AND locked.image_url IS NOT DISTINCT FROM $3
             AND locked.primary_image_tag IS NOT DISTINCT FROM $4
           RETURNING locked.image_path"#,
    )
    .bind(identity_key)
    .bind(expected_image_path)
    .bind(expected_image_url)
    .bind(expected_primary_image_tag)
    .bind(image_path)
    .bind(primary_image_tag)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(previous.map_or(
        ConditionalLocalImageUpdate::Stale,
        ConditionalLocalImageUpdate::Updated,
    ))
}

async fn set_local_image_by_column<'q, T>(
    pool: &PgPool,
    column: &'static str,
    key: T,
    image: Option<(&str, &str)>,
) -> AppResult<Option<String>>
where
    T: sqlx::Encode<'q, Postgres> + sqlx::Type<Postgres> + Send + 'q,
{
    let previous = sqlx::query_scalar::<_, Option<String>>(trusted_sql!(
        r#"WITH locked AS (
               SELECT id, image_path FROM people WHERE {column} = $1 FOR UPDATE
           )
           UPDATE people AS person
           SET image_path = $2,
               image_url = CASE WHEN $2::text IS NULL THEN NULL ELSE person.image_url END,
               primary_image_tag = $3,
               date_modified = NOW()
           FROM locked
           WHERE person.id = locked.id
           RETURNING locked.image_path"#
    ))
    .bind(key)
    .bind(image.map(|(path, _)| path))
    .bind(image.map(|(_, tag)| tag))
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(previous)
}

/// Persist a locally cached or uploaded primary portrait for a canonical person
/// identified by `identity_key`, returning any previously stored path so callers
/// can clean up unreferenced blobs.
pub async fn set_local_image(
    pool: &PgPool,
    identity_key: &str,
    image_path: &str,
    primary_image_tag: &str,
) -> AppResult<Option<String>> {
    set_local_image_by_column(
        pool,
        "identity_key",
        identity_key,
        Some((image_path, primary_image_tag)),
    )
    .await
}

/// Persist a locally cached or uploaded primary portrait for a canonical person
/// by primary ID, returning any previously stored path.
pub async fn set_local_image_by_id(
    pool: &PgPool,
    person_id: i64,
    image_path: &str,
    primary_image_tag: &str,
) -> AppResult<Option<String>> {
    set_local_image_by_column(pool, "id", person_id, Some((image_path, primary_image_tag))).await
}

/// Clear a canonical person's local and remote primary image by primary ID,
/// returning any previously stored local file path for post-commit cleanup.
pub async fn clear_local_image_by_id(pool: &PgPool, person_id: i64) -> AppResult<Option<String>> {
    set_local_image_by_column(pool, "id", person_id, None).await
}

#[cfg(test)]
mod tests {
    use super::dedup_lower_person_names;

    #[test]
    fn dedup_lower_person_names_preserves_order_and_drops_duplicates() {
        let names = vec![
            "Tom Cruise".to_string(),
            "Alice".to_string(),
            "tom cruise".to_string(),
            String::new(),
            "Édith Piaf".to_string(),
            "édith piaf".to_string(),
            "ALICE".to_string(),
        ];
        assert_eq!(
            dedup_lower_person_names(&names),
            vec!["tom cruise", "alice", "édith piaf"]
        );
    }
}

#[cfg(test)]
mod scope_tests {
    #[test]
    fn person_facet_filter_embeds_scoped_entity_ids_when_present() {
        let filter = super::PeopleFavoriteFilter {
            user_id: uuid::Uuid::nil(),
            is_favorite: true,
            include_item_types: None,
            parent_id: None,
            recursive: true,
            entity_ids: Some(&[101, 202]),
        };
        let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT 1 FROM people AS person");
        super::push_people_where(
            &mut qb,
            &[10, 20],
            Default::default(),
            Some(&filter),
            None,
            false,
        );
        let sql = qb.sql().as_str().to_owned();
        assert!(sql.contains("AND entity.id = ANY("));
    }
}
