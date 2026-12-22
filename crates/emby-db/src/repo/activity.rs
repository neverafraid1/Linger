//! Repository for activity_log table.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::ActivityLogRow;

const SELECT_COLS: &str = r#"
    entry.id,
    entry.name,
    entry.type as "type",
    entry.user_id,
    entry.activity_user_id,
    entry.item_id,
    item.public_id AS item_public_id,
    entry.date,
    entry.severity,
    entry.short_overview,
    entry.overview
"#;

pub async fn insert(
    pool: &PgPool,
    name: &str,
    log_type: &str,
    user_id: Option<Uuid>,
    item_id: Option<Uuid>,
    severity: &str,
    short_overview: Option<&str>,
    overview: Option<&str>,
) -> AppResult<i64> {
    let activity_user_id: Option<i64> = if let Some(uid) = user_id {
        if let Some(existing) = sqlx::query_scalar::<_, i64>(
            "SELECT activity_user_id FROM activity_log_user_ids WHERE user_id = $1",
        )
        .bind(uid)
        .fetch_optional(pool)
        .await?
        {
            Some(existing)
        } else {
            sqlx::query(
                "INSERT INTO activity_log_user_ids (user_id) VALUES ($1) ON CONFLICT (user_id) DO NOTHING",
            )
            .bind(uid)
            .execute(pool)
            .await?;
            sqlx::query_scalar::<_, i64>(
                "SELECT activity_user_id FROM activity_log_user_ids WHERE user_id = $1",
            )
            .bind(uid)
            .fetch_optional(pool)
            .await?
        }
    } else {
        None
    };

    let id: i64 = sqlx::query_scalar(
        r#"INSERT INTO activity_log
                (name, type, user_id, activity_user_id, item_id, severity, short_overview, overview)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
           RETURNING id"#,
    )
    .bind(name)
    .bind(log_type)
    .bind(user_id)
    .bind(activity_user_id)
    .bind(item_id)
    .bind(severity)
    .bind(short_overview)
    .bind(overview)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn get_entries(
    pool: &PgPool,
    start_index: i64,
    limit: Option<i64>,
    min_date: Option<DateTime<Utc>>,
    include_total: bool,
) -> AppResult<(Vec<ActivityLogRow>, i64)> {
    // Keep the two predicate shapes separate.  PostgreSQL can then use the
    // date index for filtered requests even after prepared-statement planning
    // would otherwise choose a generic plan for `($1 IS NULL OR date >= $1)`.
    // Emby only exposes a total when the caller supplied Limit.  Avoid an
    // otherwise needless full-table count for the unbounded export form.
    let total: i64 = if !include_total {
        0
    } else if let Some(min_date) = min_date {
        sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE date >= $1")
            .bind(min_date)
            .fetch_one(pool)
            .await?
    } else {
        sqlx::query_scalar("SELECT COUNT(*) FROM activity_log")
            .fetch_one(pool)
            .await?
    };

    let rows = match (min_date, limit) {
        (Some(min_date), Some(limit)) => {
            sqlx::query_as::<_, ActivityLogRow>(trusted_sql!(
                "SELECT {SELECT_COLS}
                 FROM activity_log entry
                 LEFT JOIN media_versions item ON item.id = entry.item_id
                 WHERE entry.date >= $1
                 ORDER BY entry.date DESC, entry.id DESC LIMIT $2 OFFSET $3"
            ))
            .bind(min_date)
            .bind(limit)
            .bind(start_index)
            .fetch_all(pool)
            .await?
        }
        (Some(min_date), None) => {
            sqlx::query_as::<_, ActivityLogRow>(trusted_sql!(
                "SELECT {SELECT_COLS}
                 FROM activity_log entry
                 LEFT JOIN media_versions item ON item.id = entry.item_id
                 WHERE entry.date >= $1
                 ORDER BY entry.date DESC, entry.id DESC OFFSET $2"
            ))
            .bind(min_date)
            .bind(start_index)
            .fetch_all(pool)
            .await?
        }
        (None, Some(limit)) => {
            sqlx::query_as::<_, ActivityLogRow>(trusted_sql!(
                "SELECT {SELECT_COLS}
                 FROM activity_log entry
                 LEFT JOIN media_versions item ON item.id = entry.item_id
                 ORDER BY entry.date DESC, entry.id DESC LIMIT $1 OFFSET $2"
            ))
            .bind(limit)
            .bind(start_index)
            .fetch_all(pool)
            .await?
        }
        (None, None) => {
            sqlx::query_as::<_, ActivityLogRow>(trusted_sql!(
                "SELECT {SELECT_COLS}
                 FROM activity_log entry
                 LEFT JOIN media_versions item ON item.id = entry.item_id
                 ORDER BY entry.date DESC, entry.id DESC OFFSET $1"
            ))
            .bind(start_index)
            .fetch_all(pool)
            .await?
        }
    };

    Ok((rows, total))
}
