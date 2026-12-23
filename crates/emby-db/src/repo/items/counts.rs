//! Item type counts and compact per-library count maintenance.

use emby_core::error::AppResult;
use sqlx::PgPool;
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
pub async fn count_by_type_for_user_in_libraries(
    pool: &PgPool,
    library_id: Option<i64>,
    library_ids: Option<&[i64]>,
    user_id: Option<Uuid>,
    is_favorite: Option<bool>,
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<(String, i64)>> {
    #[derive(sqlx::FromRow)]
    struct TypeCount {
        r#type: String,
        count: i64,
    }

    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let has_policy_filters = parental_rating_limit.is_some() || normalized_tags.is_some();

    if !has_policy_filters
        && (is_favorite.is_none() || (user_id.is_none() && is_favorite == Some(false)))
        && has_complete_library_item_counts(pool, library_id, library_ids).await?
    {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            r#"SELECT item_type, SUM(item_count)::BIGINT
               FROM library_item_counts
               WHERE ($1::bigint IS NULL OR library_id = $1)
                 AND ($2::bigint[] IS NULL OR library_id = ANY($2))
               GROUP BY item_type"#,
        )
        .bind(library_id)
        .bind(library_ids)
        .fetch_all(pool)
        .await?;
        return Ok(rows);
    }

    if is_favorite == Some(true) && user_id.is_none() {
        // Without a user context, no item can be marked favorite.
        return Ok(Vec::new());
    }
    if parental_rating_limit.is_some_and(|limit| limit < 0) {
        return Ok(Vec::new());
    }
    if library_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(Vec::new());
    }

    use sqlx::QueryBuilder;

    let mut query = QueryBuilder::new(
        "SELECT mi.type, COUNT(DISTINCT CASE WHEN mi.type IN ('Movie', 'Episode') THEN mi.id ELSE version.id END) as count FROM media_entities mi JOIN media_versions version ON version.entity_id = mi.id",
    );
    query.push(
        " WHERE (mi.is_folder = FALSE OR mi.type IN ('Series', 'BoxSet', 'MusicAlbum', 'MusicArtist'))",
    );
    if let Some(library_id) = library_id {
        query.push(" AND mi.library_id = ").push_bind(library_id);
    }
    if let Some(library_ids) = library_ids {
        query
            .push(" AND mi.library_id = ANY(")
            .push_bind(library_ids.to_vec())
            .push(")");
    }
    if let Some(limit) = parental_rating_limit {
        query
            .push(" AND (")
            .push(super::inherited_parental_rating_value_sql("mi"))
            .push(") <= ")
            .push_bind(limit);
    }
    if let Some(tags) = normalized_tags {
        if policy_inclusive {
            query
                .push(" AND jsonb_typeof(mi.tags) = 'array' AND jsonb_array_length(mi.tags) > 0 AND linlang_normalized_text_array(mi.tags) ?| ")
                .push_bind(tags);
        } else {
            query
                .push(" AND NOT (linlang_normalized_text_array(mi.tags) ?| ")
                .push_bind(tags)
                .push(")");
        }
    }
    if let (Some(expected_favorite), Some(user_id)) = (is_favorite, user_id) {
        query.push(" AND ");
        if !expected_favorite {
            query.push("NOT ");
        }
        query
            .push(
                "EXISTS (SELECT 1 FROM user_item_data uid \
                         WHERE uid.user_id = ",
            )
            .push_bind(user_id)
            .push(" AND uid.data_key = mi.user_data_key AND uid.is_favorite = TRUE)");
    }
    query.push(" GROUP BY mi.type");

    let rows: Vec<TypeCount> = query.build_query_as().fetch_all(pool).await?;

    Ok(rows.into_iter().map(|r| (r.r#type, r.count)).collect())
}

/// Returns `true` when every scoped library that holds at least one media
/// entity has a precomputed row in `library_item_counts`. If any scoped library
/// contains unrefreshed media, callers fall back to the exact `media_entities`
/// count rather than summing a partial subset of libraries.
pub(super) async fn has_complete_library_item_counts(
    pool: &PgPool,
    library_id: Option<i64>,
    library_ids: Option<&[i64]>,
) -> AppResult<bool> {
    let missing: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
                 FROM libraries l
                WHERE ($1::bigint IS NULL OR l.id = $1)
                  AND ($2::bigint[] IS NULL OR l.id = ANY($2))
                  AND NOT EXISTS (
                      SELECT 1 FROM library_item_counts c WHERE c.library_id = l.id
                  )
                  AND EXISTS (
                      SELECT 1 FROM media_entities m WHERE m.library_id = l.id
                  )
           )"#,
    )
    .bind(library_id)
    .bind(library_ids)
    .fetch_one(pool)
    .await?;
    Ok(!missing)
}

/// Refreshes the compact per-library counts after scanner maintenance. This is
/// deliberately a background operation so `/Items/Counts` stays constant-time.
pub async fn refresh_library_item_counts(pool: &PgPool, library_id: i64) -> AppResult<()> {
    sqlx::query("SELECT refresh_library_item_counts($1)")
        .bind(library_id)
        .execute(pool)
        .await?;
    Ok(())
}
