//! Canonical person metadata shared by cast credits in all libraries.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder};
use std::collections::HashSet;
use uuid::Uuid;

use emby_core::error::AppResult;

const PERSON_SELECT: &str = r#"id, public_id, identity_key, name, overview, provider_ids, external_urls,
    image_url, image_path, primary_image_tag,
    premiere_date, production_locations,
    metadata_refreshed_at, metadata_refresh_attempted_at,
    date_created, date_modified"#;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PersonRow {
    pub id: Uuid,
    pub public_id: i64,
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

use crate::repo::{VisibilityPolicy, normalize_policy_tags, parent_scope_sql, policy_filter_sql};

fn escape_like_substring(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn chinese_search_terms(
    term: &str,
    enable_chinese_search: bool,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    if !enable_chinese_search {
        return (None, None, None, None);
    }
    let normalized = emby_core::chinese::normalize_search_query(term);
    let compact = emby_core::chinese::compact_search_query(term);
    let norm_opt = (!normalized.is_empty()).then_some(normalized);
    let compact_opt =
        (!compact.is_empty() && norm_opt.as_deref() != Some(compact.as_str())).then_some(compact);
    let norm_pat = norm_opt.as_deref().map(escape_like_substring);
    let compact_pat = compact_opt.as_deref().map(escape_like_substring);
    (norm_opt, norm_pat, compact_opt, compact_pat)
}

fn person_search_predicate_sql(
    term_p: &str,
    pat_p: &str,
    norm_p: &str,
    norm_pat_p: &str,
    compact_p: &str,
    compact_pat_p: &str,
) -> String {
    format!(
        "((linlang_search_bigrams(person.name) @> linlang_search_bigrams({term_p}) \
           AND person.name ILIKE {pat_p} ESCAPE '\\') \
          OR ({norm_p}::text IS NOT NULL \
              AND person.search_text <> '' \
              AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams({norm_p}) \
              AND person.search_text LIKE {norm_pat_p} ESCAPE '\\') \
          OR ({compact_p}::text IS NOT NULL \
              AND person.search_text <> '' \
              AND linlang_search_bigrams(person.search_text) @> linlang_search_bigrams({compact_p}) \
              AND person.search_text LIKE {compact_pat_p} ESCAPE '\\'))"
    )
}

/// Return one page of visible people filtered by their user-scoped favourite
/// flag. Separates search vs non-search SQL shapes so PostgreSQL prepared
/// statements keep GIN bigram index plans instead of degrading to a seq scan.
#[allow(clippy::too_many_arguments)]
pub async fn list_page_by_favorite_in_libraries(
    pool: &PgPool,
    user_id: Uuid,
    is_favorite: bool,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    sort_by_date_created: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<PersonRow>> {
    let order = match (sort_by_date_created, descending) {
        (true, true) => "person.date_created DESC, lower(person.name), person.identity_key",
        (true, false) => "person.date_created, lower(person.name), person.identity_key",
        (false, true) => "lower(person.name) DESC, person.identity_key DESC",
        (false, false) => "lower(person.name), person.identity_key",
    };
    let favorite_predicate = if is_favorite { "EXISTS" } else { "NOT EXISTS" };
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let lowered_types: Option<Vec<String>> = include_item_types
        .filter(|types| !types.is_empty())
        .map(|types| types.iter().map(|t| t.to_ascii_lowercase()).collect());
    let search_term = search_term.map(str::trim).filter(|v| !v.is_empty());
    let Some(term) = search_term else {
        let policy_filter = policy_filter_sql("entity", "$5", "$6", "$7");
        let parent_scope = parent_scope_sql("entity", "$9", "$10");
        return Ok(sqlx::query_as(trusted_sql!(
            r#"SELECT {PERSON_SELECT}
               FROM people AS person
               WHERE {favorite_predicate} (
                   SELECT 1 FROM user_person_data data
                    WHERE data.user_id = $1
                      AND data.person_id = person.id
                      AND data.is_favorite = TRUE
               )
                 AND EXISTS (
                     SELECT 1
                       FROM person_credits AS credit
                       JOIN media_entities AS entity ON entity.id = credit.entity_id
                      WHERE credit.identity_key = person.identity_key
                        AND credit.library_id = ANY($2)
                        AND ($8::text[] IS NULL OR LOWER(entity.type) = ANY($8))
                        AND {parent_scope}
                        AND {policy_filter}
                 )
               ORDER BY {order}
               OFFSET $3 LIMIT $4"#,
        ))
        .bind(user_id)
        .bind(library_ids)
        .bind(start.max(0))
        .bind(limit.max(0))
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .bind(lowered_types.as_deref())
        .bind(parent_id)
        .bind(recursive)
        .fetch_all(pool)
        .await?);
    };
    let policy_filter = policy_filter_sql("entity", "$11", "$12", "$13");
    let parent_scope = parent_scope_sql("entity", "$15", "$16");
    let search_pattern = escape_like_substring(term);
    let (normalized_search, normalized_pattern, compact_search, compact_pattern) =
        chinese_search_terms(term, enable_chinese_search);
    let search_predicate = person_search_predicate_sql("$3", "$7", "$6", "$8", "$9", "$10");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE {favorite_predicate} (
               SELECT 1 FROM user_person_data data
                WHERE data.user_id = $1
                  AND data.person_id = person.id
                  AND data.is_favorite = TRUE
           )
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND ($14::text[] IS NULL OR LOWER(entity.type) = ANY($14))
                    AND {parent_scope}
                    AND {policy_filter}
             )
             AND {search_predicate}
           ORDER BY {order}
           OFFSET $4 LIMIT $5"#,
    ))
    .bind(user_id)
    .bind(library_ids)
    .bind(term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .bind(normalized_search)
    .bind(search_pattern)
    .bind(normalized_pattern)
    .bind(compact_search)
    .bind(compact_pattern)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .bind(lowered_types.as_deref())
    .bind(parent_id)
    .bind(recursive)
    .fetch_all(pool)
    .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn count_by_favorite_in_libraries(
    pool: &PgPool,
    user_id: Uuid,
    is_favorite: bool,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
    include_item_types: Option<&[String]>,
    parent_id: Option<Uuid>,
    recursive: bool,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> AppResult<i64> {
    let favorite_predicate = if is_favorite { "EXISTS" } else { "NOT EXISTS" };
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let lowered_types: Option<Vec<String>> = include_item_types
        .filter(|types| !types.is_empty())
        .map(|types| types.iter().map(|t| t.to_ascii_lowercase()).collect());
    let search_term = search_term.map(str::trim).filter(|v| !v.is_empty());
    let Some(term) = search_term else {
        let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
        let parent_scope = parent_scope_sql("entity", "$7", "$8");
        return Ok(sqlx::query_scalar(trusted_sql!(
            r#"SELECT COUNT(*)
               FROM people AS person
               WHERE {favorite_predicate} (
                   SELECT 1 FROM user_person_data data
                    WHERE data.user_id = $1
                      AND data.person_id = person.id
                      AND data.is_favorite = TRUE
               )
                 AND EXISTS (
                     SELECT 1
                       FROM person_credits AS credit
                       JOIN media_entities AS entity ON entity.id = credit.entity_id
                      WHERE credit.identity_key = person.identity_key
                        AND credit.library_id = ANY($2)
                        AND ($6::text[] IS NULL OR LOWER(entity.type) = ANY($6))
                        AND {parent_scope}
                        AND {policy_filter}
                 )"#,
        ))
        .bind(user_id)
        .bind(library_ids)
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .bind(lowered_types.as_deref())
        .bind(parent_id)
        .bind(recursive)
        .fetch_one(pool)
        .await?);
    };
    let policy_filter = policy_filter_sql("entity", "$9", "$10", "$11");
    let parent_scope = parent_scope_sql("entity", "$13", "$14");
    let search_pattern = escape_like_substring(term);
    let (normalized_search, normalized_pattern, compact_search, compact_pattern) =
        chinese_search_terms(term, enable_chinese_search);
    let search_predicate = person_search_predicate_sql("$3", "$5", "$4", "$6", "$7", "$8");
    Ok(sqlx::query_scalar(trusted_sql!(
        r#"SELECT COUNT(*)
           FROM people AS person
           WHERE {favorite_predicate} (
               SELECT 1 FROM user_person_data data
                WHERE data.user_id = $1
                  AND data.person_id = person.id
                  AND data.is_favorite = TRUE
           )
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND ($12::text[] IS NULL OR LOWER(entity.type) = ANY($12))
                    AND {parent_scope}
                    AND {policy_filter}
             )
             AND {search_predicate}"#,
    ))
    .bind(user_id)
    .bind(library_ids)
    .bind(term)
    .bind(normalized_search)
    .bind(search_pattern)
    .bind(normalized_pattern)
    .bind(compact_search)
    .bind(compact_pattern)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .bind(lowered_types.as_deref())
    .bind(parent_id)
    .bind(recursive)
    .fetch_one(pool)
    .await?)
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    person_id: Uuid,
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

pub async fn is_favorite(pool: &PgPool, user_id: Uuid, person_id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM user_person_data WHERE user_id = $1 AND person_id = $2 AND is_favorite = TRUE)",
    )
    .bind(user_id)
    .bind(person_id)
    .fetch_one(pool)
    .await?)
}

/// Load favourite state for a displayed page of person public IDs in one
/// indexed query. The API must not issue one favourite lookup per actor card.
pub async fn favorite_public_ids(
    pool: &PgPool,
    user_id: Uuid,
    public_ids: &[i64],
) -> AppResult<HashSet<i64>> {
    if public_ids.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(sqlx::query_scalar(
        r#"SELECT person.public_id
           FROM user_person_data data
           JOIN people person ON person.id = data.person_id
          WHERE data.user_id = $1
            AND data.is_favorite = TRUE
            AND person.public_id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(public_ids)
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
            let search_text = crate::repo::search_index::person_search_text(&stub.name);
            row.push_bind(&stub.identity_key)
                .push_bind(&stub.name)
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

pub async fn get_by_identity_in_libraries(
    pool: &PgPool,
    identity_key: &str,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.identity_key = $1
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND {policy_filter}
             )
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

pub async fn get_by_name(pool: &PgPool, name: &str) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        "SELECT {PERSON_SELECT} FROM people WHERE lower(name) = lower($1) ORDER BY identity_key LIMIT 1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?)
}

pub async fn get_by_name_in_libraries(
    pool: &PgPool,
    name: &str,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE lower(person.name) = lower($1)
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND {policy_filter}
             )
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

/// Fetch one visible stored person for each requested display name.  The
/// identity-key tie break matches [`get_by_name_in_libraries`] while avoiding
/// one round trip per item on the Persons taxonomy endpoint.
pub async fn get_by_names_in_libraries(
    pool: &PgPool,
    names: &[String],
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    if names.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let names = names
        .iter()
        .map(|name| name.to_lowercase())
        .collect::<Vec<_>>();
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT DISTINCT ON (LOWER(person.name)) {PERSON_SELECT}
             FROM people AS person
            WHERE LOWER(person.name) = ANY($1)
              AND EXISTS (
                  SELECT 1
                    FROM person_credits AS credit
                    JOIN media_entities AS entity ON entity.id = credit.entity_id
                   WHERE credit.identity_key = person.identity_key
                     AND credit.library_id = ANY($2)
                     AND {policy_filter}
              )
            ORDER BY LOWER(person.name), person.identity_key"#,
    ))
    .bind(names)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

pub async fn list_in_libraries(
    pool: &PgPool,
    library_ids: Option<&[Uuid]>,
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$2", "$3", "$4");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND ($1::uuid[] IS NULL OR credit.library_id = ANY($1))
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
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    sort_by_date_created: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<PersonRow>> {
    let order = match (sort_by_date_created, descending) {
        (true, true) => "person.date_created DESC, lower(person.name), person.identity_key",
        (true, false) => "person.date_created, lower(person.name), person.identity_key",
        (false, true) => "lower(person.name) DESC, person.identity_key DESC",
        (false, false) => "lower(person.name), person.identity_key",
    };
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let search_term = search_term.map(str::trim).filter(|v| !v.is_empty());
    let Some(term) = search_term else {
        let policy_filter = policy_filter_sql("entity", "$4", "$5", "$6");
        return Ok(sqlx::query_as(trusted_sql!(
            r#"SELECT {PERSON_SELECT}
               FROM people AS person
               WHERE EXISTS (
                   SELECT 1
                     FROM person_credits AS credit
                     JOIN media_entities AS entity ON entity.id = credit.entity_id
                    WHERE credit.identity_key = person.identity_key
                      AND credit.library_id = ANY($1)
                      AND {policy_filter}
               )
               ORDER BY {order}
               OFFSET $2 LIMIT $3"#,
        ))
        .bind(library_ids)
        .bind(start.max(0))
        .bind(limit.max(0))
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .fetch_all(pool)
        .await?);
    };
    let policy_filter = policy_filter_sql("entity", "$10", "$11", "$12");
    let search_pattern = escape_like_substring(term);
    let (normalized_search, normalized_pattern, compact_search, compact_pattern) =
        chinese_search_terms(term, enable_chinese_search);
    let search_predicate = person_search_predicate_sql("$2", "$6", "$5", "$7", "$8", "$9");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
                  AND {policy_filter}
           )
             AND {search_predicate}
           ORDER BY {order}
           OFFSET $3 LIMIT $4"#,
    ))
    .bind(library_ids)
    .bind(term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .bind(normalized_search)
    .bind(search_pattern)
    .bind(normalized_pattern)
    .bind(compact_search)
    .bind(compact_pattern)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

/// A page for the mixed ItemsService virtual-Person source.
#[allow(clippy::too_many_arguments)]
pub async fn list_mixed_items_page_in_libraries(
    pool: &PgPool,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
    sort_by_date_created: bool,
    descending: bool,
    start: i64,
    limit: i64,
) -> AppResult<Vec<PersonRow>> {
    let direction = if descending { "DESC" } else { "ASC" };
    let ascii_sort_name = "translate(person.name, 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz') COLLATE \"C\"";
    let order = if sort_by_date_created {
        format!(
            "person.date_created {direction} NULLS LAST, {ascii_sort_name} {direction}, person.identity_key {direction}"
        )
    } else {
        format!("{ascii_sort_name} {direction}, person.identity_key {direction}")
    };
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let search_term = search_term.map(str::trim).filter(|v| !v.is_empty());
    let Some(term) = search_term else {
        let policy_filter = policy_filter_sql("entity", "$4", "$5", "$6");
        return Ok(sqlx::query_as(trusted_sql!(
            r#"SELECT {PERSON_SELECT}
               FROM people AS person
               WHERE EXISTS (
                   SELECT 1
                     FROM person_credits AS credit
                     JOIN media_entities AS entity ON entity.id = credit.entity_id
                    WHERE credit.identity_key = person.identity_key
                      AND credit.library_id = ANY($1)
                      AND {policy_filter}
               )
               ORDER BY {order}
               OFFSET $2 LIMIT $3"#,
        ))
        .bind(library_ids)
        .bind(start.max(0))
        .bind(limit.max(0))
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .fetch_all(pool)
        .await?);
    };
    let policy_filter = policy_filter_sql("entity", "$10", "$11", "$12");
    let search_pattern = escape_like_substring(term);
    let (normalized_search, normalized_pattern, compact_search, compact_pattern) =
        chinese_search_terms(term, enable_chinese_search);
    let search_predicate = person_search_predicate_sql("$2", "$6", "$5", "$7", "$8", "$9");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
                  AND {policy_filter}
           )
             AND {search_predicate}
           ORDER BY {order}
           OFFSET $3 LIMIT $4"#,
    ))
    .bind(library_ids)
    .bind(term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .bind(normalized_search)
    .bind(search_pattern)
    .bind(normalized_pattern)
    .bind(compact_search)
    .bind(compact_pattern)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

pub async fn count_in_libraries(
    pool: &PgPool,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> AppResult<i64> {
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let search_term = search_term.map(str::trim).filter(|v| !v.is_empty());
    let Some(term) = search_term else {
        let policy_filter = policy_filter_sql("entity", "$2", "$3", "$4");
        return Ok(sqlx::query_scalar(trusted_sql!(
            r#"SELECT COUNT(*)
               FROM people AS person
               WHERE EXISTS (
                   SELECT 1
                     FROM person_credits AS credit
                     JOIN media_entities AS entity ON entity.id = credit.entity_id
                    WHERE credit.identity_key = person.identity_key
                      AND credit.library_id = ANY($1)
                      AND {policy_filter}
               )"#,
        ))
        .bind(library_ids)
        .bind(policy.parental_rating_limit)
        .bind(normalized_tags.as_deref())
        .bind(policy.tag_blocking_mode_inclusive)
        .fetch_one(pool)
        .await?);
    };
    let policy_filter = policy_filter_sql("entity", "$8", "$9", "$10");
    let search_pattern = escape_like_substring(term);
    let (normalized_search, normalized_pattern, compact_search, compact_pattern) =
        chinese_search_terms(term, enable_chinese_search);
    let search_predicate = person_search_predicate_sql("$2", "$4", "$3", "$5", "$6", "$7");
    Ok(sqlx::query_scalar(trusted_sql!(
        r#"SELECT COUNT(*)
           FROM people AS person
           WHERE EXISTS (
               SELECT 1
                 FROM person_credits AS credit
                 JOIN media_entities AS entity ON entity.id = credit.entity_id
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
                  AND {policy_filter}
           )
             AND {search_predicate}"#,
    ))
    .bind(library_ids)
    .bind(term)
    .bind(normalized_search)
    .bind(search_pattern)
    .bind(normalized_pattern)
    .bind(compact_search)
    .bind(compact_pattern)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_one(pool)
    .await?)
}

/// Resolves a person for a client-facing numeric ID without expanding every
/// `media_entities.people` JSON array.
pub async fn get_by_public_id(pool: &PgPool, public_id: i64) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT} FROM people WHERE public_id = $1
           ORDER BY date_created, identity_key
           LIMIT 1"#,
    ))
    .bind(public_id)
    .fetch_optional(pool)
    .await?)
}

/// Resolves a person only when at least one visible library contains a
/// policy-visible relational credit for it.
pub async fn get_by_public_id_in_libraries(
    pool: &PgPool,
    public_id: i64,
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Option<PersonRow>> {
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.public_id = $1
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND {policy_filter}
             )
           ORDER BY person.date_created, person.identity_key
           LIMIT 1"#,
    ))
    .bind(public_id)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_optional(pool)
    .await?)
}

/// Resolves a set of client-facing person IDs within the caller's visible
/// libraries and visibility policy. This is the batched counterpart of
/// [`get_by_public_id_in_libraries`] for `/Items?Ids=` virtual-person entries.
pub async fn get_by_public_ids_in_libraries(
    pool: &PgPool,
    public_ids: &[i64],
    library_ids: &[Uuid],
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PersonRow>> {
    if public_ids.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let policy_filter = policy_filter_sql("entity", "$3", "$4", "$5");
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT DISTINCT ON (person.public_id) {PERSON_SELECT}
           FROM people AS person
           WHERE person.public_id = ANY($1)
             AND EXISTS (
                 SELECT 1
                   FROM person_credits AS credit
                   JOIN media_entities AS entity ON entity.id = credit.entity_id
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
                    AND {policy_filter}
             )
           ORDER BY person.public_id, person.date_created, person.identity_key"#,
    ))
    .bind(public_ids)
    .bind(library_ids)
    .bind(policy.parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy.tag_blocking_mode_inclusive)
    .fetch_all(pool)
    .await?)
}

/// Populates the indexed public ID column after its migration. New rows use
/// Rebuilds the denormalized client projection for one media entity. `Id`
/// remains the canonical identity key used by `person_credits`; `PublicId`
/// and `PrimaryImageTag` are read caches that can be regenerated from
/// `people`.
pub async fn cache_item_person_projection(pool: &PgPool, item_id: Uuid) -> AppResult<()> {
    sqlx::query(
        r#"WITH target AS (
               SELECT entity.id,
                      entity.people AS old_people,
                      (
                          SELECT COALESCE(
                              jsonb_agg(
                                  CASE
                                      WHEN person.public_id IS NULL THEN
                                          credit.value - 'PublicId' - 'PrimaryImageTag'
                                      ELSE
                                          CASE
                                              WHEN person.primary_image_tag IS NULL THEN
                                                  jsonb_set(
                                                      credit.value - 'PrimaryImageTag',
                                                      '{PublicId}',
                                                      to_jsonb(person.public_id::text),
                                                      true
                                                  )
                                              ELSE
                                                  jsonb_set(
                                                      jsonb_set(
                                                          credit.value,
                                                          '{PublicId}',
                                                          to_jsonb(person.public_id::text),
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
                          )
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
           )
           UPDATE media_entities AS entity
           SET people = target.new_people
           FROM target
           WHERE entity.id = target.id
             AND entity.people IS DISTINCT FROM target.new_people"#,
    )
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Materializes any missing canonical person rows for one item's credits and
/// refreshes its projection cache. This is used by the administrator metadata
/// editor, whose People payload may introduce identities outside a scrape.
pub async fn materialize_item_credits(pool: &PgPool, item_id: Uuid) -> AppResult<()> {
    let inserted: Vec<(Uuid, String)> = sqlx::query_as(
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
        let ids: Vec<Uuid> = inserted.iter().map(|(id, _)| *id).collect();
        let search_texts: Vec<String> = inserted
            .iter()
            .map(|(_, name)| crate::repo::search_index::person_search_text(name))
            .collect();
        sqlx::query(
            r#"UPDATE people AS target
               SET search_text = updates.search_text
               FROM UNNEST($1::uuid[], $2::text[]) AS updates(id, search_text)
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
    sqlx::query(
        r#"UPDATE media_entities AS entity
           SET people = (
               SELECT COALESCE(
                   jsonb_agg(
                       CASE
                           WHEN person.public_id IS NULL THEN
                               credit.value - 'PublicId' - 'PrimaryImageTag'
                           ELSE
                               CASE
                                   WHEN person.primary_image_tag IS NULL THEN
                                       jsonb_set(
                                           credit.value - 'PrimaryImageTag',
                                           '{PublicId}',
                                           to_jsonb(person.public_id::text),
                                           true
                                       )
                                   ELSE
                                       jsonb_set(
                                           jsonb_set(
                                               credit.value,
                                               '{PublicId}',
                                               to_jsonb(person.public_id::text),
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
               )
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
             )"#,
    )
    .execute(pool)
    .await?;

    super::settings::set(pool, COMPLETION_SETTING, "complete").await?;
    Ok(inserted)
}

/// Atomically reserve missing or stale remote lookups in one batch. Concurrent
/// title scrapes see no row returned and reuse the metadata written by the
/// winner. Failed lookups are retried after one hour; complete profiles refresh
/// after thirty days without re-scraping every repeated cast credit.
pub async fn claim_metadata_refreshes(
    pool: &PgPool,
    identity_keys: &[String],
) -> AppResult<Vec<String>> {
    if identity_keys.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_scalar::<_, String>(
        r#"UPDATE people
           SET metadata_refresh_attempted_at = NOW(), date_modified = NOW()
           WHERE identity_key = ANY($1)
             AND (
                 (metadata_refreshed_at IS NULL
                  AND (metadata_refresh_attempted_at IS NULL
                       OR metadata_refresh_attempted_at < NOW() - INTERVAL '1 hour'))
                 OR metadata_refreshed_at < NOW() - INTERVAL '30 days'
             )
           RETURNING identity_key"#,
    )
    .bind(identity_keys)
    .fetch_all(pool)
    .await?)
}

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
    let search_text = crate::repo::search_index::person_search_text(name);
    sqlx::query(
        r#"UPDATE people SET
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
               image_url = COALESCE($8, people.image_url),
               image_path = COALESCE($9, people.image_path),
               primary_image_tag = COALESCE($10, people.primary_image_tag),
               metadata_refreshed_at = NOW(),
               date_modified = NOW()
           WHERE identity_key = $1"#,
    )
    .bind(identity_key)
    .bind(name)
    .bind(overview)
    .bind(provider_ids)
    .bind(external_urls)
    .bind(premiere_date)
    .bind(production_locations)
    .bind(image_url)
    .bind(image_path)
    .bind(primary_image_tag)
    .bind(&search_text)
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

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        "SELECT {PERSON_SELECT} FROM people WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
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
    let previous = sqlx::query_scalar::<_, Option<String>>(
        r#"WITH old AS (
               SELECT image_path FROM people WHERE identity_key = $1
           ), updated AS (
               UPDATE people
               SET image_path = $2,
                   primary_image_tag = $3,
                   date_modified = NOW()
               WHERE identity_key = $1
               RETURNING id
           )
           SELECT old.image_path FROM old JOIN updated ON TRUE"#,
    )
    .bind(identity_key)
    .bind(image_path)
    .bind(primary_image_tag)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(previous)
}

/// Persist a locally cached or uploaded primary portrait for a canonical person
/// by primary UUID, returning any previously stored path.
pub async fn set_local_image_by_id(
    pool: &PgPool,
    person_id: Uuid,
    image_path: &str,
    primary_image_tag: &str,
) -> AppResult<Option<String>> {
    let previous = sqlx::query_scalar::<_, Option<String>>(
        r#"WITH old AS (
               SELECT image_path FROM people WHERE id = $1
           ), updated AS (
               UPDATE people
               SET image_path = $2,
                   primary_image_tag = $3,
                   date_modified = NOW()
               WHERE id = $1
               RETURNING id
           )
           SELECT old.image_path FROM old JOIN updated ON TRUE"#,
    )
    .bind(person_id)
    .bind(image_path)
    .bind(primary_image_tag)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(previous)
}

/// Clear a canonical person's local and remote primary image by primary UUID,
/// returning any previously stored local file path for post-commit cleanup.
pub async fn clear_local_image_by_id(pool: &PgPool, person_id: Uuid) -> AppResult<Option<String>> {
    let previous = sqlx::query_scalar::<_, Option<String>>(
        r#"WITH old AS (
               SELECT image_path FROM people WHERE id = $1
           ), updated AS (
               UPDATE people
               SET image_path = NULL,
                   image_url = NULL,
                   primary_image_tag = NULL,
                   date_modified = NOW()
               WHERE id = $1
               RETURNING id
           )
           SELECT old.image_path FROM old JOIN updated ON TRUE"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(previous)
}
