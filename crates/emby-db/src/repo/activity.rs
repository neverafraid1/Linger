//! Repository for activity_log table.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::{Executor, PgPool, Postgres, QueryBuilder};
use tokio::sync::watch;
use uuid::Uuid;

use crate::models::ActivityLogRow;

const SELECT_COLS: &str = r#"
    entry.id,
    entry.name,
    entry.type as "type",
    entry.user_id,
    entry.activity_user_id,
    entry.item_id,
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

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &PgPool,
    name: &str,
    log_type: &str,
    user_id: Option<Uuid>,
    item_id: Option<i64>,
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
    item_id: Option<i64>,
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

    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    query.push(SELECT_COLS).push(" FROM activity_log entry");
    if let Some(min_date) = min_date {
        query.push(" WHERE entry.date >= ").push_bind(min_date);
    }
    query.push(" ORDER BY entry.date DESC, entry.id DESC");
    if let Some(limit) = limit {
        query.push(" LIMIT ").push_bind(limit);
    }
    query.push(" OFFSET ").push_bind(start_index);
    let rows = query
        .build_query_as::<ActivityLogRow>()
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

/// Deletes expired `activity_log` rows in bounded batches, checking optional
/// cancellation between batches. `user_notifications` stores persistent
/// notification/webhook subscriptions and is intentionally never pruned here.
pub async fn delete_older_than_batched(
    pool: &PgPool,
    cutoff: DateTime<Utc>,
    batch_size: i64,
    cancel_rx: Option<&watch::Receiver<bool>>,
) -> AppResult<u64> {
    let batch_size = batch_size.clamp(100, 10_000);
    let mut total_deleted: u64 = 0;
    loop {
        if cancel_rx.is_some_and(|rx| *rx.borrow()) {
            break;
        }
        let res = sqlx::query(
            r#"WITH doomed AS (
                   SELECT id
                   FROM activity_log
                   WHERE date < $1
                   ORDER BY date ASC, id ASC
                   LIMIT $2
               )
               DELETE FROM activity_log
               WHERE id IN (SELECT id FROM doomed)"#,
        )
        .bind(cutoff)
        .bind(batch_size)
        .execute(pool)
        .await?;
        let deleted = res.rows_affected();
        total_deleted = total_deleted.saturating_add(deleted);
        if (deleted as i64) < batch_size {
            break;
        }
    }
    Ok(total_deleted)
}

/// Allowlisted lock-free PostgreSQL daily maintenance statements.
///
/// Strictly excludes blocking table-rewrite commands (`VACUUM FULL`, `REINDEX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockFreeMaintenanceOp {
    AnalyzeMediaEntities,
    AnalyzeMediaVersions,
    AnalyzeImages,
    AnalyzeUserItemData,
    AnalyzeActivityLog,
    VacuumAnalyzeActivityLog,
    VacuumAnalyzeSessions,
    VacuumAnalyzePlaybackActivity,
}

impl LockFreeMaintenanceOp {
    pub const fn sql(self) -> &'static str {
        match self {
            Self::AnalyzeMediaEntities => "ANALYZE media_entities",
            Self::AnalyzeMediaVersions => "ANALYZE media_versions",
            Self::AnalyzeImages => "ANALYZE images",
            Self::AnalyzeUserItemData => "ANALYZE user_item_data",
            Self::AnalyzeActivityLog => "ANALYZE activity_log",
            Self::VacuumAnalyzeActivityLog => "VACUUM (ANALYZE) activity_log",
            Self::VacuumAnalyzeSessions => "VACUUM (ANALYZE) sessions",
            Self::VacuumAnalyzePlaybackActivity => "VACUUM (ANALYZE) playback_activity",
        }
    }
}

/// Executes a single lock-free PostgreSQL maintenance statement directly on
/// `pool` via the simple query protocol outside any transaction block.
pub async fn run_lock_free_maintenance_op(
    pool: &PgPool,
    op: LockFreeMaintenanceOp,
) -> AppResult<()> {
    pool.execute(op.sql()).await?;
    Ok(())
}
