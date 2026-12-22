//! Persistence for Emby-compatible notification / webhook subscriptions.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::UserNotificationRow;

const SELECT_COLUMNS: &str = r#"
    id, notifier_key, friendly_name, enabled, user_id,
    user_ids, device_ids, library_ids, event_ids,
    is_self_notification, group_items, options, custom_headers,
    created_at, updated_at
"#;

#[derive(Debug, Clone)]
pub struct UpsertUserNotification {
    pub id: Uuid,
    pub notifier_key: String,
    pub friendly_name: String,
    pub enabled: bool,
    pub user_id: Option<Uuid>,
    pub user_ids: Vec<Uuid>,
    pub device_ids: Vec<String>,
    pub library_ids: Vec<Uuid>,
    pub event_ids: Vec<String>,
    pub is_self_notification: bool,
    pub group_items: bool,
    pub options: JsonValue,
    pub custom_headers: JsonValue,
}

pub async fn list_all(pool: &PgPool) -> AppResult<Vec<UserNotificationRow>> {
    let sql = trusted_sql!(
        "SELECT {SELECT_COLUMNS} FROM user_notifications ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query_as::<_, UserNotificationRow>(sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn list_by_user(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<UserNotificationRow>> {
    let sql = trusted_sql!(
        "SELECT {SELECT_COLUMNS} FROM user_notifications \
         WHERE user_id = $1 \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query_as::<_, UserNotificationRow>(sql)
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn list_enabled_webhooks(pool: &PgPool) -> AppResult<Vec<UserNotificationRow>> {
    let sql = trusted_sql!(
        "SELECT {SELECT_COLUMNS} FROM user_notifications \
         WHERE notifier_key = 'webhooks' AND enabled = TRUE \
         ORDER BY created_at ASC, id ASC"
    );
    let rows = sqlx::query_as::<_, UserNotificationRow>(sql)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<UserNotificationRow>> {
    let sql = trusted_sql!("SELECT {SELECT_COLUMNS} FROM user_notifications WHERE id = $1");
    let row = sqlx::query_as::<_, UserNotificationRow>(sql)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

pub async fn upsert(
    pool: &PgPool,
    entry: &UpsertUserNotification,
) -> AppResult<UserNotificationRow> {
    let sql = trusted_sql!(
        r#"INSERT INTO user_notifications (
               id, notifier_key, friendly_name, enabled, user_id,
               user_ids, device_ids, library_ids, event_ids,
               is_self_notification, group_items, options, custom_headers
           )
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
           ON CONFLICT (id) DO UPDATE SET
               notifier_key = EXCLUDED.notifier_key,
               friendly_name = EXCLUDED.friendly_name,
               enabled = EXCLUDED.enabled,
               user_id = EXCLUDED.user_id,
               user_ids = EXCLUDED.user_ids,
               device_ids = EXCLUDED.device_ids,
               library_ids = EXCLUDED.library_ids,
               event_ids = EXCLUDED.event_ids,
               is_self_notification = EXCLUDED.is_self_notification,
               group_items = EXCLUDED.group_items,
               options = EXCLUDED.options,
               custom_headers = EXCLUDED.custom_headers,
               updated_at = NOW()
           RETURNING {SELECT_COLUMNS}"#
    );
    let row = sqlx::query_as::<_, UserNotificationRow>(sql)
        .bind(entry.id)
        .bind(&entry.notifier_key)
        .bind(&entry.friendly_name)
        .bind(entry.enabled)
        .bind(entry.user_id)
        .bind(&entry.user_ids)
        .bind(&entry.device_ids)
        .bind(&entry.library_ids)
        .bind(&entry.event_ids)
        .bind(entry.is_self_notification)
        .bind(entry.group_items)
        .bind(&entry.options)
        .bind(&entry.custom_headers)
        .fetch_one(pool)
        .await?;
    Ok(row)
}

pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<bool> {
    let result = sqlx::query("DELETE FROM user_notifications WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}
