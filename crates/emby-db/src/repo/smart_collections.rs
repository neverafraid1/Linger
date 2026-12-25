//! Repository for `smart_collections` (rule-driven global `BoxSet` collections).

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde_json::Value;
use sqlx::PgPool;

use crate::models::SmartCollectionRow;

pub async fn list_all(pool: &PgPool) -> AppResult<Vec<SmartCollectionRow>> {
    let rows = sqlx::query_as::<_, SmartCollectionRow>(
        r#"SELECT sc.collection_id,
                  c.name,
                  sc.collection_type,
                  sc.config,
                  sc.matched_count,
                  sc.last_synced_at,
                  sc.created_at,
                  sc.updated_at
             FROM smart_collections sc
             JOIN collections c ON c.id = sc.collection_id
            ORDER BY sc.created_at ASC, sc.collection_id ASC"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_by_collection_id(
    pool: &PgPool,
    collection_id: i64,
) -> AppResult<Option<SmartCollectionRow>> {
    let row = sqlx::query_as::<_, SmartCollectionRow>(
        r#"SELECT sc.collection_id,
                  c.name,
                  sc.collection_type,
                  sc.config,
                  sc.matched_count,
                  sc.last_synced_at,
                  sc.created_at,
                  sc.updated_at
             FROM smart_collections sc
             JOIN collections c ON c.id = sc.collection_id
            WHERE sc.collection_id = $1"#,
    )
    .bind(collection_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn upsert(
    pool: &PgPool,
    collection_id: i64,
    collection_type: &str,
    config: &Value,
    matched_count: i32,
    last_synced_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO smart_collections (
               collection_id, collection_type, config, matched_count, last_synced_at,
               created_at, updated_at
           )
           VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
           ON CONFLICT (collection_id) DO UPDATE SET
               collection_type = EXCLUDED.collection_type,
               config = EXCLUDED.config,
               matched_count = EXCLUDED.matched_count,
               last_synced_at = EXCLUDED.last_synced_at,
               updated_at = NOW()"#,
    )
    .bind(collection_id)
    .bind(collection_type)
    .bind(config)
    .bind(matched_count)
    .bind(last_synced_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_sync_stats(
    pool: &PgPool,
    collection_id: i64,
    matched_count: i32,
    synced_at: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE smart_collections
              SET matched_count = $2,
                  last_synced_at = $3,
                  updated_at = NOW()
            WHERE collection_id = $1"#,
    )
    .bind(collection_id)
    .bind(matched_count)
    .bind(synced_at)
    .execute(pool)
    .await?;
    Ok(())
}
