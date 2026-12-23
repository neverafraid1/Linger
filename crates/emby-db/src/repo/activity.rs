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

async fn resolve_activity_user_id(pool: &PgPool, uid: Uuid) -> AppResult<Option<i64>> {
    if let Some(existing) = sqlx::query_scalar::<_, i64>(
        "SELECT activity_user_id FROM activity_log_user_ids WHERE user_id = $1",
    )
    .bind(uid)
    .fetch_optional(pool)
    .await?
    {
        return Ok(Some(existing));
    }
    sqlx::query(
        "INSERT INTO activity_log_user_ids (user_id) VALUES ($1) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(uid)
    .execute(pool)
    .await?;
    let resolved = sqlx::query_scalar::<_, i64>(
        "SELECT activity_user_id FROM activity_log_user_ids WHERE user_id = $1",
    )
    .bind(uid)
    .fetch_optional(pool)
    .await?;
    Ok(resolved)
}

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
    let activity_user_id = match user_id {
        Some(uid) => resolve_activity_user_id(pool, uid).await?,
        None => None,
    };
    insert_row(
        pool,
        name,
        log_type,
        user_id,
        activity_user_id,
        item_id,
        severity,
        short_overview,
        overview,
    )
    .await
}

/// Insert an activity entry for a user that has already been removed from
/// `users`: preserves the stable numeric `activity_user_id` while writing
/// `user_id = NULL` so the `activity_log_user_id_fkey` constraint is satisfied.
pub async fn insert_for_deleted_user(
    pool: &PgPool,
    name: &str,
    log_type: &str,
    deleted_user_id: Uuid,
    severity: &str,
    short_overview: Option<&str>,
    overview: Option<&str>,
) -> AppResult<i64> {
    let activity_user_id = resolve_activity_user_id(pool, deleted_user_id).await?;
    insert_row(
        pool,
        name,
        log_type,
        None,
        activity_user_id,
        None,
        severity,
        short_overview,
        overview,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_row(
    pool: &PgPool,
    name: &str,
    log_type: &str,
    user_id: Option<Uuid>,
    activity_user_id: Option<i64>,
    item_id: Option<Uuid>,
    severity: &str,
    short_overview: Option<&str>,
    overview: Option<&str>,
) -> AppResult<i64> {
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
