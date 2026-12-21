//! Repository for api_keys table.

use emby_core::error::AppResult;
use sqlx::PgPool;

use crate::models::ApiKeyRow;

const SELECT_COLS: &str = r#"
    id, key, name, user_id, created_at, last_used_at,
    app_version, reported_device_id, device_id, device_name, ip_address
"#;

pub async fn count_all(pool: &PgPool) -> AppResult<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_keys")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

pub async fn list_page(pool: &PgPool, offset: i64, limit: i64) -> AppResult<Vec<ApiKeyRow>> {
    let rows = sqlx::query_as::<_, ApiKeyRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM api_keys ORDER BY id ASC OFFSET $1 LIMIT $2"
    ))
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &PgPool,
    key: &str,
    name: &str,
    app_version: &str,
    reported_device_id: &str,
    device_id: i64,
    device_name: &str,
    ip_address: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO api_keys
              (key, name, app_version, reported_device_id, device_id, device_name, ip_address)
           VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(key)
    .bind(name)
    .bind(app_version)
    .bind(reported_device_id)
    .bind(device_id)
    .bind(device_name)
    .bind(ip_address)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_by_key(pool: &PgPool, key: &str) -> AppResult<u64> {
    let rows = sqlx::query("DELETE FROM api_keys WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(rows)
}

pub async fn delete_by_id(pool: &PgPool, id: i64) -> AppResult<Vec<String>> {
    let deleted_keys =
        sqlx::query_scalar::<_, String>("DELETE FROM api_keys WHERE id = $1 RETURNING key")
            .bind(id)
            .fetch_all(pool)
            .await?;
    Ok(deleted_keys)
}

pub async fn get_by_key(pool: &PgPool, key: &str) -> AppResult<Option<ApiKeyRow>> {
    let row = sqlx::query_as::<_, ApiKeyRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM api_keys WHERE key = $1"
    ))
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn touch_last_used(pool: &PgPool, key: &str) -> AppResult<()> {
    sqlx::query("UPDATE api_keys SET last_used_at = NOW() WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}
