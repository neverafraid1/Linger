//! Repository for devices table.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::models::DeviceRow;

const SELECT_COLS: &str = "internal_id, id, name, custom_name, app_name, app_version, last_user_id, last_user_name, date_last_activity, is_disabled, options";

/// Look up a device by its client-reported string ID, falling back to its
/// numeric `internal_id` when the identifier parses as an integer.
pub async fn find_by_identifier(pool: &PgPool, identifier: &str) -> AppResult<Option<DeviceRow>> {
    let reported = sqlx::query_as::<_, DeviceRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM devices WHERE id = $1 LIMIT 1"
    ))
    .bind(identifier)
    .fetch_optional(pool)
    .await?;
    if reported.is_some() {
        return Ok(reported);
    }

    let Ok(internal_id) = identifier.trim().parse::<i64>() else {
        return Ok(None);
    };
    let row = sqlx::query_as::<_, DeviceRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM devices WHERE internal_id = $1 LIMIT 1"
    ))
    .bind(internal_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn count_all(pool: &PgPool) -> AppResult<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM devices")
        .fetch_one(pool)
        .await?;
    Ok(count)
}

pub async fn list_page(pool: &PgPool, offset: i64, limit: i64) -> AppResult<Vec<DeviceRow>> {
    let rows = sqlx::query_as::<_, DeviceRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM devices ORDER BY date_last_activity DESC NULLS LAST, internal_id DESC OFFSET $1 LIMIT $2"
    ))
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn delete_with_sessions(pool: &PgPool, reported_device_id: &str) -> AppResult<()> {
    let mut transaction = pool.begin().await?;
    sqlx::query("DELETE FROM sessions WHERE device_id = $1")
        .bind(reported_device_id)
        .execute(&mut *transaction)
        .await?;
    sqlx::query("DELETE FROM devices WHERE id = $1")
        .bind(reported_device_id)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn update_custom_name(
    pool: &PgPool,
    reported_device_id: &str,
    custom_name: Option<&str>,
) -> AppResult<()> {
    sqlx::query("UPDATE devices SET custom_name = $2 WHERE id = $1")
        .bind(reported_device_id)
        .bind(custom_name)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn internal_id_by_reported_id(
    pool: &PgPool,
    reported_device_id: &str,
) -> AppResult<Option<i64>> {
    let id = sqlx::query_scalar::<_, i64>("SELECT internal_id FROM devices WHERE id = $1")
        .bind(reported_device_id)
        .fetch_optional(pool)
        .await?;
    Ok(id)
}

pub async fn internal_ids_by_reported_ids(
    pool: &PgPool,
    reported_device_ids: &[String],
) -> AppResult<HashMap<String, i64>> {
    if reported_device_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT id, internal_id FROM devices WHERE id = ANY($1)",
    )
    .bind(reported_device_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_activity(
    pool: &PgPool,
    device_id: &str,
    device_name: Option<&str>,
    app_name: Option<&str>,
    app_version: Option<&str>,
    last_user_id: Uuid,
    last_user_name: &str,
    options: &JsonValue,
) -> AppResult<()> {
    upsert_session_device(
        pool,
        device_id,
        device_name,
        app_name,
        app_version,
        Some(last_user_id),
        Some(last_user_name),
        options,
        true,
        true,
    )
    .await
}

pub async fn is_disabled(pool: &PgPool, device_id: &str) -> AppResult<bool> {
    let disabled = sqlx::query_scalar::<_, bool>("SELECT is_disabled FROM devices WHERE id = $1")
        .bind(device_id)
        .fetch_optional(pool)
        .await?
        .unwrap_or(false);
    Ok(disabled)
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_session_device(
    pool: &PgPool,
    device_id: &str,
    device_name: Option<&str>,
    app_name: Option<&str>,
    app_version: Option<&str>,
    last_user_id: Option<Uuid>,
    last_user_name: Option<&str>,
    options: &JsonValue,
    update_identity: bool,
    update_options: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO devices
              (id, name, app_name, app_version, last_user_id, last_user_name,
               date_last_activity, is_disabled, options)
           VALUES ($1, $2, $3, $4, $5, $6, NOW(), FALSE, $7)
           ON CONFLICT (id) DO UPDATE SET
               name = CASE WHEN $8 THEN COALESCE(EXCLUDED.name, devices.name) ELSE devices.name END,
               app_name = CASE WHEN $8 THEN COALESCE(EXCLUDED.app_name, devices.app_name) ELSE devices.app_name END,
               app_version = CASE WHEN $8 THEN COALESCE(EXCLUDED.app_version, devices.app_version) ELSE devices.app_version END,
               last_user_id = COALESCE(EXCLUDED.last_user_id, devices.last_user_id),
               last_user_name = COALESCE(EXCLUDED.last_user_name, devices.last_user_name),
               date_last_activity = NOW(),
               options = CASE WHEN $9 THEN devices.options || EXCLUDED.options ELSE devices.options END"#,
    )
    .bind(device_id)
    .bind(device_name)
    .bind(app_name)
    .bind(app_version)
    .bind(last_user_id)
    .bind(last_user_name)
    .bind(options)
    .bind(update_identity)
    .bind(update_options)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SELECT_COLS;

    #[test]
    fn device_query_selects_persisted_internal_id() {
        assert!(SELECT_COLS.starts_with("internal_id,"));
    }
}
