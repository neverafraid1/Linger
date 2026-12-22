//! Repository for server_settings table.
//! Key-value store for runtime-configurable server settings.

use emby_core::error::AppResult;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::HashMap;

/// Get a single setting value by key.
pub async fn get(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT value FROM server_settings WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(v,)| v))
}

/// Get all settings as a HashMap.
pub async fn get_all(pool: &PgPool) -> AppResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM server_settings")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Upsert a single setting.
pub async fn set(pool: &PgPool, key: &str, value: &str) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO server_settings (key, value, updated_at)
           VALUES ($1, $2, NOW())
           ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = NOW()"#,
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// Upsert a single setting inside an existing database transaction.
pub async fn set_tx(tx: &mut Transaction<'_, Postgres>, key: &str, value: &str) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO server_settings (key, value, updated_at)
           VALUES ($1, $2, NOW())
           ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = NOW()"#,
    )
    .bind(key)
    .bind(value)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Delete a setting (revert to env/default).
pub async fn delete(pool: &PgPool, key: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM server_settings WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically upsert (`Some(value)`) and/or delete (`None`) settings in a
/// single database transaction.
pub async fn apply_batch(pool: &PgPool, updates: &[(&str, Option<&str>)]) -> AppResult<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for &(key, value) in updates {
        if let Some(value) = value {
            sqlx::query(
                r#"INSERT INTO server_settings (key, value, updated_at)
                   VALUES ($1, $2, NOW())
                   ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = NOW()"#,
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query("DELETE FROM server_settings WHERE key = $1")
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
