//! Persistent status for detached Emby import operations.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde::Serialize;
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportJobRow {
    pub id: Uuid,
    pub scope: String,
    pub source_url: String,
    pub state: String,
    pub phase: String,
    pub current_name: Option<String>,
    pub current_type: Option<String>,
    pub processed: i64,
    pub total: i64,
    pub imported: i64,
    pub skipped: i64,
    pub failed: i64,
    pub message: String,
    pub error: Option<String>,
    pub summary_json: Value,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct EmbyImportJobLibraryRow {
    pub job_id: Uuid,
    pub source_library_id: String,
    pub name: String,
    pub collection_type: String,
    pub state: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportLibrary<'a> {
    pub source_library_id: &'a str,
    pub name: &'a str,
    pub collection_type: &'a str,
}

#[derive(Debug, Clone)]
pub struct ProgressUpdate<'a> {
    pub phase: &'a str,
    pub current_name: Option<&'a str>,
    pub current_type: Option<&'a str>,
    pub processed: usize,
    pub total: usize,
    pub imported: usize,
    pub skipped: usize,
    pub failed: usize,
    pub message: &'a str,
    pub done: bool,
    pub cancelled: bool,
    pub error: Option<&'a str>,
    pub summary_json: Option<&'a Value>,
}

pub async fn create_with_id(
    pool: &PgPool,
    id: Uuid,
    scope: &str,
    source_url: &str,
) -> AppResult<EmbyImportJobRow> {
    Ok(sqlx::query_as(
        r#"INSERT INTO emby_import_jobs (id, scope, source_url, message)
           VALUES ($1, $2, $3, '等待后台任务启动')
           RETURNING id, scope, source_url, state, phase, current_name, current_type,
                     processed, total, imported, skipped, failed, message, error,
                     summary_json, created_at, started_at, completed_at"#,
    )
    .bind(id)
    .bind(scope)
    .bind(source_url)
    .fetch_one(pool)
    .await?)
}

pub async fn mark_running(pool: &PgPool, id: Uuid) -> AppResult<bool> {
    let affected = sqlx::query(
        "UPDATE emby_import_jobs SET state = 'Running', started_at = NOW(), message = '后台导入正在启动' WHERE id = $1 AND state = 'Queued'",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected > 0)
}

pub async fn mark_failed(pool: &PgPool, id: Uuid, error: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE emby_import_jobs SET state = 'Failed', error = $2, message = $2, completed_at = NOW() WHERE id = $1 AND state IN ('Queued', 'Running')",
    )
    .bind(id)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_cancelled(pool: &PgPool, id: Uuid, message: &str) -> AppResult<bool> {
    let mut transaction = pool.begin().await?;
    let affected = sqlx::query(
        r#"UPDATE emby_import_jobs
              SET state = 'Cancelled',
                  phase = 'cancelled',
                  current_name = NULL,
                  current_type = NULL,
                  message = $2,
                  error = NULL,
                  completed_at = NOW()
            WHERE id = $1
              AND state IN ('Queued', 'Running')"#,
    )
    .bind(id)
    .bind(message)
    .execute(&mut *transaction)
    .await?
    .rows_affected();
    if affected > 0 {
        sqlx::query(
            r#"UPDATE emby_import_job_libraries
                  SET state = 'Cancelled', error = $2
                WHERE job_id = $1
                  AND state IN ('Pending', 'Running')"#,
        )
        .bind(id)
        .bind(message)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(affected > 0)
}

pub async fn cancel_unfinished_libraries(
    pool: &PgPool,
    job_id: Uuid,
    reason: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE emby_import_job_libraries
              SET state = 'Cancelled', error = $2
            WHERE job_id = $1
              AND state IN ('Pending', 'Running')"#,
    )
    .bind(job_id)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update(pool: &PgPool, id: Uuid, progress: ProgressUpdate<'_>) -> AppResult<()> {
    let state = if progress.done {
        if progress.cancelled {
            "Cancelled"
        } else if progress.error.is_some() {
            "Failed"
        } else {
            "Completed"
        }
    } else {
        "Running"
    };
    sqlx::query(
        r#"UPDATE emby_import_jobs
           SET state = $2, phase = $3, current_name = $4, current_type = $5,
               processed = $6, total = $7, imported = $8, skipped = $9, failed = $10,
               message = $11, error = $12,
               summary_json = COALESCE($14, summary_json),
               completed_at = CASE WHEN $13 THEN NOW() ELSE NULL END
           WHERE id = $1
             AND state IN ('Queued', 'Running')"#,
    )
    .bind(id)
    .bind(state)
    .bind(progress.phase)
    .bind(progress.current_name)
    .bind(progress.current_type)
    .bind(i64::try_from(progress.processed).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.total).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.imported).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.skipped).unwrap_or(i64::MAX))
    .bind(i64::try_from(progress.failed).unwrap_or(i64::MAX))
    .bind(progress.message)
    .bind(progress.error)
    .bind(progress.done)
    .bind(progress.summary_json)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list(pool: &PgPool) -> AppResult<Vec<EmbyImportJobRow>> {
    Ok(sqlx::query_as(
        r#"SELECT id, scope, source_url, state, phase, current_name, current_type,
                  processed, total, imported, skipped, failed, message, error,
                  summary_json, created_at, started_at, completed_at
           FROM emby_import_jobs
           ORDER BY created_at DESC"#,
    )
    .fetch_all(pool)
    .await?)
}

pub async fn register_libraries(
    pool: &PgPool,
    job_id: Uuid,
    libraries: &[ImportLibrary<'_>],
) -> AppResult<()> {
    if libraries.is_empty() {
        return Ok(());
    }
    let source_library_ids: Vec<&str> = libraries.iter().map(|l| l.source_library_id).collect();
    let names: Vec<&str> = libraries.iter().map(|l| l.name).collect();
    let collection_types: Vec<&str> = libraries.iter().map(|l| l.collection_type).collect();
    sqlx::query(
        r#"INSERT INTO emby_import_job_libraries
               (job_id, source_library_id, name, collection_type)
           SELECT $1, source_library_id, name, collection_type
           FROM UNNEST($2::text[], $3::text[], $4::text[])
                AS entries(source_library_id, name, collection_type)
           ON CONFLICT (job_id, source_library_id) DO NOTHING"#,
    )
    .bind(job_id)
    .bind(&source_library_ids)
    .bind(&names)
    .bind(&collection_types)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_library_running(
    pool: &PgPool,
    job_id: Uuid,
    source_library_id: &str,
) -> AppResult<()> {
    update_library_state(pool, job_id, source_library_id, "Running", None).await
}

pub async fn mark_library_completed(
    pool: &PgPool,
    job_id: Uuid,
    source_library_id: &str,
) -> AppResult<()> {
    update_library_state(pool, job_id, source_library_id, "Completed", None).await
}

pub async fn mark_library_failed(
    pool: &PgPool,
    job_id: Uuid,
    source_library_id: &str,
    error: &str,
) -> AppResult<()> {
    update_library_state(pool, job_id, source_library_id, "Failed", Some(error)).await
}

async fn update_library_state(
    pool: &PgPool,
    job_id: Uuid,
    source_library_id: &str,
    state: &str,
    error: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE emby_import_job_libraries SET state = $3, error = $4 WHERE job_id = $1 AND source_library_id = $2",
    )
    .bind(job_id)
    .bind(source_library_id)
    .bind(state)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list_libraries(
    pool: &PgPool,
    job_ids: &[Uuid],
) -> AppResult<Vec<EmbyImportJobLibraryRow>> {
    if job_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"SELECT job_id, source_library_id, name, collection_type, state, error
           FROM emby_import_job_libraries
           WHERE job_id = ANY($1)
           ORDER BY name"#,
    )
    .bind(job_ids)
    .fetch_all(pool)
    .await?)
}

/// A detached job cannot safely resume because its API key intentionally is
/// never persisted.  Make the interruption explicit after a process restart.
pub async fn fail_interrupted(pool: &PgPool) -> AppResult<u64> {
    let mut transaction = pool.begin().await?;
    let affected = sqlx::query(
        "UPDATE emby_import_jobs SET state = 'Failed', error = 'Linlang restarted before this import finished', message = '服务重启导致导入中断', completed_at = NOW() WHERE state IN ('Queued', 'Running')",
    )
    .execute(&mut *transaction)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE emby_import_job_libraries SET state = 'Failed', error = 'Linlang restarted before this import finished' WHERE state IN ('Pending', 'Running')",
    )
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(affected)
}

pub async fn delete_finished(pool: &PgPool, job_id: Uuid) -> AppResult<bool> {
    let affected = sqlx::query(
        "DELETE FROM emby_import_jobs WHERE id = $1 AND state IN ('Completed', 'Failed', 'Cancelled')",
    )
    .bind(job_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected > 0)
}
