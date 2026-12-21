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

/// Return one page of visible people filtered by their user-scoped favourite
/// flag. This is deliberately relational: a `/Persons?Filters=IsFavorite`
/// request must never expand every cast-credit row before paging.
pub async fn list_page_by_favorite_in_libraries(
    pool: &PgPool,
    user_id: Uuid,
    is_favorite: bool,
    library_ids: &[Uuid],
    search_term: Option<&str>,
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
                 SELECT 1 FROM person_credits AS credit
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
             )
             AND ($3::text IS NULL OR (
                 linger_search_bigrams(person.name) @> linger_search_bigrams($3)
                 AND person.name ILIKE '%' || $3 || '%'
             ))
           ORDER BY {order}
           OFFSET $4 LIMIT $5"#,
    ))
    .bind(user_id)
    .bind(library_ids)
    .bind(search_term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .fetch_all(pool)
    .await?)
}

pub async fn count_by_favorite_in_libraries(
    pool: &PgPool,
    user_id: Uuid,
    is_favorite: bool,
    library_ids: &[Uuid],
    search_term: Option<&str>,
) -> AppResult<i64> {
    let favorite_predicate = if is_favorite { "EXISTS" } else { "NOT EXISTS" };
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
                 SELECT 1 FROM person_credits AS credit
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
             )
             AND ($3::text IS NULL OR (
                 linger_search_bigrams(person.name) @> linger_search_bigrams($3)
                 AND person.name ILIKE '%' || $3 || '%'
             ))"#,
    ))
    .bind(user_id)
    .bind(library_ids)
    .bind(search_term)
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

pub async fn upsert_stub(pool: &PgPool, stub: &PersonStub) -> AppResult<PersonRow> {
    let inserted: Option<PersonRow> = sqlx::query_as(
        r#"INSERT INTO people (identity_key, name, provider_ids, image_url)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (identity_key) DO NOTHING
           RETURNING id, public_id, identity_key, name, overview, provider_ids, external_urls,
                     image_url, image_path, primary_image_tag,
                     metadata_refreshed_at, metadata_refresh_attempted_at,
                     date_created, date_modified"#,
    )
    .bind(&stub.identity_key)
    .bind(&stub.name)
    .bind(&stub.provider_ids)
    .bind(&stub.image_url)
    .fetch_optional(pool)
    .await?;
    if let Some(row) = inserted {
        return Ok(row);
    }
    get_by_identity(pool, &stub.identity_key)
        .await?
        .ok_or_else(|| {
            emby_core::error::AppError::NotFound(format!(
                "Person '{}' disappeared after insert conflict",
                stub.identity_key
            ))
        })
}

/// Upsert every credit stub for one title in bounded batches, then load the
/// canonical rows in one query. A typical title has dozens of credits; doing
/// an insert/conflict select and a refresh claim for every person makes title
/// scraping database-round-trip bound.
pub async fn upsert_stubs(pool: &PgPool, stubs: &[PersonStub]) -> AppResult<Vec<PersonRow>> {
    if stubs.is_empty() {
        return Ok(Vec::new());
    }

    for chunk in stubs.chunks(1_000) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO people (identity_key, name, provider_ids, image_url) ",
        );
        query.push_values(chunk, |mut row, stub| {
            row.push_bind(&stub.identity_key)
                .push_bind(&stub.name)
                .push_bind(&stub.provider_ids)
                .push_bind(&stub.image_url);
        });
        query.push(
            r#" ON CONFLICT (identity_key) DO UPDATE SET
                    name = CASE
                        WHEN BTRIM(people.name) = '' THEN EXCLUDED.name
                        ELSE people.name
                    END,
                    provider_ids = people.provider_ids || EXCLUDED.provider_ids,
                    image_url = COALESCE(people.image_url, EXCLUDED.image_url),
                    date_modified = NOW()
                WHERE (BTRIM(people.name) = '' AND BTRIM(EXCLUDED.name) <> '')
                   OR people.provider_ids IS DISTINCT FROM people.provider_ids || EXCLUDED.provider_ids
                   OR (people.image_url IS NULL AND EXCLUDED.image_url IS NOT NULL)"#,
        );
        query.build().execute(pool).await?;
    }

    let identity_keys = stubs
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
) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.identity_key = $1
             AND EXISTS (
                 SELECT 1 FROM person_credits AS credit
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
             )
           LIMIT 1"#,
    ))
    .bind(identity_key)
    .bind(library_ids)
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
) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE lower(person.name) = lower($1)
             AND EXISTS (
                 SELECT 1 FROM person_credits AS credit
                  WHERE credit.identity_key = person.identity_key
                    AND credit.library_id = ANY($2)
             )
           ORDER BY person.identity_key
           LIMIT 1"#,
    ))
    .bind(name)
    .bind(library_ids)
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
) -> AppResult<Vec<PersonRow>> {
    if names.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let names = names
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<Vec<_>>();
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT DISTINCT ON (LOWER(person.name)) {PERSON_SELECT}
             FROM people AS person
            WHERE LOWER(person.name) = ANY($1)
              AND EXISTS (
                  SELECT 1 FROM person_credits AS credit
                   WHERE credit.identity_key = person.identity_key
                     AND credit.library_id = ANY($2)
              )
            ORDER BY LOWER(person.name), person.identity_key"#,
    ))
    .bind(names)
    .bind(library_ids)
    .fetch_all(pool)
    .await?)
}

pub async fn list_in_libraries(
    pool: &PgPool,
    library_ids: Option<&[Uuid]>,
) -> AppResult<Vec<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE ($1::uuid[] IS NULL OR EXISTS (
               SELECT 1 FROM person_credits AS credit
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
           ))
           ORDER BY lower(person.name), person.identity_key"#,
    ))
    .bind(library_ids)
    .fetch_all(pool)
    .await?)
}

/// Returns one client-facing page of people. Ordering before limiting lets the
/// planner use `people_name_ci_idx` and stop after the requested page instead
/// of materializing every visible credit in the API process.
pub async fn list_page_in_libraries(
    pool: &PgPool,
    library_ids: &[Uuid],
    search_term: Option<&str>,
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
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1 FROM person_credits AS credit
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
           )
             AND ($2::text IS NULL OR (
                 linger_search_bigrams(person.name) @> linger_search_bigrams($2)
                 AND person.name ILIKE '%' || $2 || '%'
             ))
           ORDER BY {order}
           OFFSET $3 LIMIT $4"#,
    ))
    .bind(library_ids)
    .bind(search_term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .fetch_all(pool)
    .await?)
}

/// A page for the mixed ItemsService virtual-Person source. The API layer's
/// merge comparator applies ASCII-only case folding and Rust's bytewise String
/// ordering; use the equivalent PostgreSQL expression so taking a prefix here
/// remains correct after media and Person candidates are merged in memory.
pub async fn list_mixed_items_page_in_libraries(
    pool: &PgPool,
    library_ids: &[Uuid],
    search_term: Option<&str>,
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
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE EXISTS (
               SELECT 1 FROM person_credits AS credit
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
           )
             AND ($2::text IS NULL OR (
                 linger_search_bigrams(person.name) @> linger_search_bigrams($2)
                 AND person.name ILIKE '%' || $2 || '%'
             ))
           ORDER BY {order}
           OFFSET $3 LIMIT $4"#,
    ))
    .bind(library_ids)
    .bind(search_term)
    .bind(start.max(0))
    .bind(limit.max(0))
    .fetch_all(pool)
    .await?)
}

pub async fn count_in_libraries(
    pool: &PgPool,
    library_ids: &[Uuid],
    search_term: Option<&str>,
) -> AppResult<i64> {
    Ok(sqlx::query_scalar(
        r#"SELECT COUNT(*)
           FROM people AS person
           WHERE EXISTS (
               SELECT 1 FROM person_credits AS credit
                WHERE credit.identity_key = person.identity_key
                  AND credit.library_id = ANY($1)
           )
             AND ($2::text IS NULL OR (
                 linger_search_bigrams(person.name) @> linger_search_bigrams($2)
                 AND person.name ILIKE '%' || $2 || '%'
             ))"#,
    )
    .bind(library_ids)
    .bind(search_term)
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
/// relational credit for it.
pub async fn get_by_public_id_in_libraries(
    pool: &PgPool,
    public_id: i64,
    library_ids: &[Uuid],
) -> AppResult<Option<PersonRow>> {
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT {PERSON_SELECT}
           FROM people AS person
           WHERE person.public_id = $1
             AND EXISTS (
                 SELECT 1
                 FROM person_credits AS credit
                 WHERE credit.identity_key = person.identity_key
                   AND credit.library_id = ANY($2)
             )
           ORDER BY person.date_created, person.identity_key
           LIMIT 1"#,
    ))
    .bind(public_id)
    .bind(library_ids)
    .fetch_optional(pool)
    .await?)
}

/// Resolves a set of client-facing person IDs within the caller's visible
/// libraries. This is the batched counterpart of
/// [`get_by_public_id_in_libraries`] for `/Items?Ids=` virtual-person entries.
pub async fn get_by_public_ids_in_libraries(
    pool: &PgPool,
    public_ids: &[i64],
    library_ids: &[Uuid],
) -> AppResult<Vec<PersonRow>> {
    if public_ids.is_empty() || library_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(trusted_sql!(
        r#"SELECT DISTINCT ON (person.public_id) {PERSON_SELECT}
           FROM people AS person
           WHERE person.public_id = ANY($1)
             AND EXISTS (
                 SELECT 1
                 FROM person_credits AS credit
                 WHERE credit.identity_key = person.identity_key
                   AND credit.library_id = ANY($2)
             )
           ORDER BY person.public_id, person.date_created, person.identity_key"#,
    ))
    .bind(public_ids)
    .bind(library_ids)
    .fetch_all(pool)
    .await?)
}

/// Populates the indexed public ID column after its migration. New rows use
/// the shared media-resource sequence; this only touches older rows.
pub async fn backfill_public_ids(pool: &PgPool) -> AppResult<u64> {
    const BATCH_SIZE: i64 = 1_000;
    let mut updated = 0;

    loop {
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT id, nextval('emby_public_media_id_seq') FROM people WHERE public_id IS NULL ORDER BY id LIMIT $1",
        )
        .bind(BATCH_SIZE)
        .fetch_all(pool)
        .await?;
        if rows.is_empty() {
            return Ok(updated);
        }

        let mut query = QueryBuilder::<Postgres>::new(
            "UPDATE people AS person SET public_id = updates.public_id FROM (",
        );
        query.push_values(rows.iter(), |mut row, (id, public_id)| {
            row.push_bind(id).push_bind(public_id);
        });
        query.push(") AS updates(id, public_id) WHERE person.id = updates.id");
        updated += query.build().execute(pool).await?.rows_affected();
    }
}

/// Rebuilds the denormalized client projection for one media entity. `Id`
/// remains the canonical identity key used by `person_credits`; `PublicId`
/// and `PrimaryImageTag` are read caches that can be regenerated from
/// `people`.
pub async fn cache_item_person_projection(pool: &PgPool, item_id: Uuid) -> AppResult<()> {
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
               FROM jsonb_array_elements(
                   CASE
                       WHEN jsonb_typeof(entity.people) = 'array' THEN entity.people
                       ELSE '[]'::jsonb
                   END
               ) WITH ORDINALITY AS credit(value, ordinality)
               LEFT JOIN people AS person
                 ON person.identity_key = BTRIM(credit.value->>'Id')
           )
           WHERE entity.id = (
               SELECT version.entity_id
               FROM media_versions AS version
               WHERE version.id = $1
           )"#,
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
    sqlx::query(
        r#"INSERT INTO people (identity_key, name, provider_ids, image_url)
           SELECT DISTINCT ON (BTRIM(credit.value->>'Id'))
                  BTRIM(credit.value->>'Id'),
                  BTRIM(credit.value->>'Name'),
                  COALESCE(credit.value->'ProviderIds', '{}'::jsonb),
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
           ON CONFLICT (identity_key) DO NOTHING"#,
    )
    .bind(item_id)
    .execute(pool)
    .await?;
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
            "INSERT INTO people (identity_key, name, provider_ids, image_url) ",
        );
        query.push_values(chunk, |mut row, person| {
            row.push_bind(&person.identity_key)
                .push_bind(&person.name)
                .push_bind(serde_json::json!({}))
                .push_bind(Option::<String>::None);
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

/// Atomically reserve a missing or stale remote lookup. Concurrent title
/// scrapes see no row returned and reuse the metadata written by the winner.
/// Failed lookups are retried after one hour; complete profiles refresh after
/// thirty days without re-scraping every repeated cast credit.
pub async fn claim_metadata_refresh(pool: &PgPool, identity_key: &str) -> AppResult<bool> {
    Ok(sqlx::query_scalar::<_, Uuid>(
        r#"UPDATE people
           SET metadata_refresh_attempted_at = NOW(), date_modified = NOW()
           WHERE identity_key = $1
             AND (
                 (metadata_refreshed_at IS NULL
                  AND (metadata_refresh_attempted_at IS NULL
                       OR metadata_refresh_attempted_at < NOW() - INTERVAL '1 hour'))
                 OR metadata_refreshed_at < NOW() - INTERVAL '30 days'
             )
           RETURNING id"#,
    )
    .bind(identity_key)
    .fetch_optional(pool)
    .await?
    .is_some())
}

/// Batched counterpart of [`claim_metadata_refresh`]. Returns only identities
/// reserved by this caller, preserving the same retry and refresh windows.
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
    sqlx::query(
        r#"UPDATE people SET
               name = $2,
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
