//! Item type counts and compact per-library count maintenance.

use emby_core::error::AppResult;
use sqlx::PgPool;
use uuid::Uuid;

pub async fn count_by_type(
    pool: &PgPool,
    library_id: Option<Uuid>,
) -> AppResult<Vec<(String, i64)>> {
    count_by_type_for_user(pool, library_id, None, None).await
}

pub async fn count_by_type_for_user(
    pool: &PgPool,
    library_id: Option<Uuid>,
    user_id: Option<Uuid>,
    is_favorite: Option<bool>,
) -> AppResult<Vec<(String, i64)>> {
    count_by_type_for_user_in_libraries(pool, library_id, None, user_id, is_favorite).await
}

pub async fn count_by_type_for_user_in_libraries(
    pool: &PgPool,
    library_id: Option<Uuid>,
    library_ids: Option<&[Uuid]>,
    user_id: Option<Uuid>,
    is_favorite: Option<bool>,
) -> AppResult<Vec<(String, i64)>> {
    #[derive(sqlx::FromRow)]
    struct TypeCount {
        r#type: String,
        count: i64,
    }

    if is_favorite.is_none() {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            r#"SELECT item_type, SUM(item_count)::BIGINT
               FROM library_item_counts
               WHERE ($1::uuid IS NULL OR library_id = $1)
                 AND ($2::uuid[] IS NULL OR library_id = ANY($2))
               GROUP BY item_type"#,
        )
        .bind(library_id)
        .bind(library_ids)
        .fetch_all(pool)
        .await?;
        return Ok(rows);
    }

    use sqlx::QueryBuilder;

    let mut query = QueryBuilder::new(
        "SELECT mi.type, COUNT(DISTINCT CASE WHEN mi.type IN ('Movie', 'Episode') THEN mi.id ELSE version.id END) as count FROM media_entities mi JOIN media_versions version ON version.entity_id = mi.id",
    );
    if let (Some(user_id), Some(_)) = (user_id, is_favorite) {
        query
            .push(" LEFT JOIN user_item_data uid ON uid.item_id = version.id AND uid.user_id = ")
            .push_bind(user_id);
    }
    query.push(" WHERE (mi.is_folder = FALSE OR mi.type IN ('Series', 'BoxSet', 'MusicAlbum', 'MusicArtist'))");
    if let Some(library_id) = library_id {
        query.push(" AND mi.library_id = ").push_bind(library_id);
    }
    if let Some(library_ids) = library_ids {
        if library_ids.is_empty() {
            query.push(" AND FALSE");
        } else {
            query
                .push(" AND mi.library_id = ANY(")
                .push_bind(library_ids.to_vec())
                .push(")");
        }
    }
    if let Some(is_favorite) = is_favorite {
        query
            .push(" AND COALESCE(uid.is_favorite, FALSE) = ")
            .push_bind(is_favorite);
    }
    query.push(" GROUP BY mi.type");

    let rows: Vec<TypeCount> = query.build_query_as().fetch_all(pool).await?;

    Ok(rows.into_iter().map(|r| (r.r#type, r.count)).collect())
}

/// Refreshes the compact per-library counts after scanner maintenance. This is
/// deliberately a background operation so `/Items/Counts` stays constant-time.
pub async fn refresh_library_item_counts(pool: &PgPool, library_id: Uuid) -> AppResult<()> {
    sqlx::query("SELECT refresh_library_item_counts($1)")
        .bind(library_id)
        .execute(pool)
        .await?;
    Ok(())
}
