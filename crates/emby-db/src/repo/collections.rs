//! Repository for collections and collection_items tables.

use emby_core::error::AppResult;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::CollectionRow;

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<CollectionRow>> {
    let row = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked FROM collections WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<CollectionRow>> {
    let rows = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked FROM collections ORDER BY name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn favorite_ids(
    pool: &PgPool,
    user_id: Uuid,
    collection_ids: &[Uuid],
) -> AppResult<std::collections::HashSet<Uuid>> {
    if collection_ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let ids = sqlx::query_scalar(
        "SELECT collection_id FROM user_collection_data WHERE user_id = $1 AND collection_id = ANY($2) AND is_favorite = TRUE",
    )
    .bind(user_id)
    .bind(collection_ids)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
    is_favorite: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_collection_data (user_id, collection_id, is_favorite)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, collection_id)
           DO UPDATE SET is_favorite = EXCLUDED.is_favorite"#,
    )
    .bind(user_id)
    .bind(collection_id)
    .bind(is_favorite)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch only the requested collections.  Callers that merge BoxSets with an
/// explicit media-ID list preserve client order themselves, so the database
/// need not scan and return every collection first.
pub async fn get_by_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<CollectionRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked FROM collections WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn insert(
    pool: &PgPool,
    name: &str,
    user_id: Option<Uuid>,
    is_locked: bool,
) -> AppResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, default_name, default_is_locked) VALUES ($1,$2,$3,$1,$3) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(is_locked)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn insert_with_items(
    pool: &PgPool,
    name: &str,
    user_id: Option<Uuid>,
    item_ids: &[Uuid],
    is_locked: bool,
) -> AppResult<Uuid> {
    if item_ids.is_empty() {
        return insert(pool, name, user_id, is_locked).await;
    }
    let mut transaction = pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, default_name, default_is_locked) VALUES ($1,$2,$3,$1,$3) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(is_locked)
    .fetch_one(&mut *transaction)
    .await?;
    let sort_orders: Vec<i64> = (0..item_ids.len())
        .map(|index| i64::try_from(index).unwrap_or(i64::MAX))
        .collect();
    sqlx::query(
        r#"INSERT INTO collection_items (collection_id, item_id, sort_order)
           SELECT $1, item_id, sort_order
           FROM UNNEST($2::uuid[], $3::bigint[]) AS entries(item_id, sort_order)
           ON CONFLICT (collection_id, item_id) DO NOTHING"#,
    )
    .bind(id)
    .bind(item_ids)
    .bind(&sort_orders)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(id)
}

/// Create or refresh a collection imported from another Emby server.
///
/// The source identity makes repeated imports idempotent even for hand-made
/// BoxSets without provider IDs. Membership is replaced transactionally so a
/// source-side removal cannot leave stale items in Linger.
pub async fn upsert_imported(
    pool: &PgPool,
    source_server_id: &str,
    source_item_id: &str,
    name: &str,
    overview: Option<&str>,
    provider_ids: &Value,
    is_locked: bool,
    item_ids: &[Uuid],
) -> AppResult<Uuid> {
    let mut transaction = pool.begin().await?;
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO collections (
               name, user_id, overview, provider_ids, is_locked,
               default_name, default_is_locked, source_server_id, source_item_id
           )
           VALUES ($1, NULL, $2, $3, $4, $1, $4, $5, $6)
           ON CONFLICT (source_server_id, source_item_id)
               WHERE source_server_id IS NOT NULL AND source_item_id IS NOT NULL
           DO UPDATE SET
               name = EXCLUDED.name,
               overview = EXCLUDED.overview,
               provider_ids = EXCLUDED.provider_ids,
               is_locked = EXCLUDED.is_locked,
               default_name = EXCLUDED.default_name,
               default_is_locked = EXCLUDED.default_is_locked,
               date_modified = NOW()
           RETURNING id"#,
    )
    .bind(name)
    .bind(overview)
    .bind(provider_ids)
    .bind(is_locked)
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_one(&mut *transaction)
    .await?;

    sqlx::query("DELETE FROM collection_items WHERE collection_id = $1")
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    let mut unique_items = Vec::with_capacity(item_ids.len());
    let mut seen = std::collections::HashSet::with_capacity(item_ids.len());
    for item_id in item_ids {
        if seen.insert(*item_id) {
            unique_items.push(*item_id);
        }
    }
    if !unique_items.is_empty() {
        let sort_orders: Vec<i64> = (0..unique_items.len())
            .map(|index| i64::try_from(index).unwrap_or(i64::MAX))
            .collect();
        sqlx::query(
            r#"INSERT INTO collection_items (collection_id, item_id, sort_order)
               SELECT $1, item_id, sort_order
               FROM UNNEST($2::uuid[], $3::bigint[]) AS entries(item_id, sort_order)"#,
        )
        .bind(id)
        .bind(&unique_items)
        .bind(&sort_orders)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(id)
}

pub async fn update_remote_metadata(
    pool: &PgPool,
    id: Uuid,
    overview: Option<&str>,
    provider_ids: serde_json::Value,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE collections
           SET overview = $2, provider_ids = $3, date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(overview)
    .bind(provider_ids)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_manual_metadata(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    overview: Option<&str>,
    update_overview: bool,
    provider_ids: Option<&serde_json::Value>,
    is_locked: Option<bool>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE collections
           SET name = COALESCE($2, name),
               overview = CASE WHEN $4 THEN $3 ELSE overview END,
               provider_ids = COALESCE($5, provider_ids),
               is_locked = COALESCE($6, is_locked),
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(name)
    .bind(overview)
    .bind(update_overview)
    .bind(provider_ids)
    .bind(is_locked)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn reset_metadata_to_defaults(pool: &PgPool, id: Uuid) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE collections
           SET name = default_name,
               overview = NULL,
               provider_ids = '{}'::jsonb,
               is_locked = default_is_locked,
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically delete a collection and its polymorphic `images` rows, returning
/// removed paths for post-commit file cleanup.
pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    let removed_images: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = 'Collection' AND owner_id = $1 RETURNING path",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM collections WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(removed_images)
}

pub async fn get_item_ids(pool: &PgPool, collection_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT item_id FROM collection_items WHERE collection_id = $1 ORDER BY sort_order",
    )
    .bind(collection_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

pub async fn add_items(pool: &PgPool, collection_id: Uuid, item_ids: &[Uuid]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    // Serialize additions per collection. Without this row lock, concurrent
    // requests can observe the same MAX(sort_order) and assign overlapping
    // positions, leaving later reads dependent on unspecified tie ordering.
    sqlx::query("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
        .bind(collection_id)
        .execute(&mut *transaction)
        .await?;
    let max_order: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(sort_order), -1)::bigint FROM collection_items WHERE collection_id = $1",
    )
    .bind(collection_id)
    .fetch_one(&mut *transaction)
    .await?;

    let sort_orders: Vec<i64> = (0..item_ids.len())
        .map(|index| {
            let offset = i64::try_from(index).unwrap_or(i64::MAX);
            max_order.saturating_add(1).saturating_add(offset)
        })
        .collect();
    sqlx::query(
        r#"INSERT INTO collection_items (collection_id, item_id, sort_order)
           SELECT $1, item_id, sort_order
           FROM UNNEST($2::uuid[], $3::bigint[]) AS entries(item_id, sort_order)
           ON CONFLICT (collection_id, item_id) DO NOTHING"#,
    )
    .bind(collection_id)
    .bind(item_ids)
    .bind(&sort_orders)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn remove_items(pool: &PgPool, collection_id: Uuid, item_ids: &[Uuid]) -> AppResult<()> {
    sqlx::query("DELETE FROM collection_items WHERE collection_id = $1 AND item_id = ANY($2)")
        .bind(collection_id)
        .bind(item_ids)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, sqlx::FromRow)]
pub struct CollectionBrowseSummary {
    pub collection_id: Uuid,
    pub visible_child_count: i64,
    pub contains_requested_item: bool,
}

pub async fn get_browse_summaries(
    pool: &PgPool,
    collection_ids: &[Uuid],
    visible_library_ids: &[Uuid],
    requested_item_ids: &[Uuid],
) -> AppResult<Vec<CollectionBrowseSummary>> {
    if collection_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<CollectionBrowseSummary> = sqlx::query_as(
        r#"SELECT collection.id AS collection_id,
                  COUNT(version.id) FILTER (WHERE version.library_id = ANY($2)) AS visible_child_count,
                  COALESCE(BOOL_OR(member.item_id = ANY($3)), FALSE) AS contains_requested_item
           FROM unnest($1::uuid[]) AS collection(id)
           LEFT JOIN collection_items member ON member.collection_id = collection.id
           LEFT JOIN media_versions version ON version.id = member.item_id
           GROUP BY collection.id"#,
    )
    .bind(collection_ids)
    .bind(visible_library_ids)
    .bind(requested_item_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
