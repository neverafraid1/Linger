//! Scrape history belongs to the canonical entity. Pending work belongs to a version.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use emby_core::error::AppResult;
use sqlx::{Executor, PgPool, Postgres, Row, types::Json};

use crate::models::{EntityScrapeState, ScrapeQueueItem};

pub fn sanitize_scrape_error(error: &str) -> String {
    emby_core::redaction::redact_log_text(&error.replace('\0', ""))
        .chars()
        .take(500)
        .collect()
}

pub async fn record_scrape_outcome<'e>(
    pool: impl Executor<'e, Database = Postgres>,
    entity_id: i64,
    status: &str,
    error: Option<&str>,
    next_retry_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE media_entities SET scrape_status = $2, scrape_error = $3,
                scrape_attempted_at = NOW(), scrape_next_retry_at = $4
         WHERE id = $1",
    )
    .bind(entity_id)
    .bind(status)
    .bind(
        error
            .filter(|_| status == "failed")
            .map(sanitize_scrape_error),
    )
    .bind(next_retry_at.filter(|_| status != "ok"))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn is_scrape_in_backoff(pool: &PgPool, entity_id: i64) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM media_entities WHERE id = $1 AND scrape_next_retry_at > NOW())",
    )
    .bind(entity_id)
    .fetch_one(pool)
    .await?)
}

pub async fn get_entity_scrape_states(
    pool: &PgPool,
    entity_ids: &[i64],
) -> AppResult<HashMap<i64, EntityScrapeState>> {
    let mut states = HashMap::with_capacity(entity_ids.len());
    if entity_ids.is_empty() {
        return Ok(states);
    }
    let rows = sqlx::query(
        "SELECT id, scrape_status, scrape_error, scrape_attempted_at, scrape_next_retry_at
         FROM media_entities WHERE id = ANY($1)",
    )
    .bind(entity_ids)
    .fetch_all(pool)
    .await?;
    for row in rows {
        states.insert(
            row.try_get("id")?,
            EntityScrapeState {
                status: row.try_get("scrape_status")?,
                error: row.try_get("scrape_error")?,
                attempted_at: row.try_get("scrape_attempted_at")?,
                next_retry_at: row.try_get("scrape_next_retry_at")?,
            },
        );
    }
    Ok(states)
}

/// Only persist live versions eligible for automatic scraping. A rescan may
/// supply newer paths but must retain any retry deadline and attempt count.
pub async fn enqueue_scrape_queue_items(
    pool: &PgPool,
    items: &[ScrapeQueueItem],
) -> AppResult<u64> {
    if items.is_empty() {
        return Ok(0);
    }
    let result = sqlx::query(
        r#"INSERT INTO metadata_scrape_queue AS q
               (item_id, library_id, item_type, name, production_year, media_path,
                nfo_path, image_paths, force_title_search, is_new)
           SELECT DISTINCT ON (i.item_id)
                  i.item_id, i.library_id, i.item_type, i.name, i.production_year,
                  COALESCE(i.media_path, v.path), i.nfo_path, i.image_paths,
                  i.force_title_search, i.is_new
           FROM jsonb_to_recordset($1::jsonb) AS i(
               item_id bigint, library_id bigint, item_type text, name text, production_year int,
               media_path text, nfo_path text, image_paths jsonb, force_title_search bool, is_new bool
           )
           JOIN media_versions v ON v.id = i.item_id AND v.library_id = i.library_id
           JOIN media_entities e ON e.id = v.entity_id
           WHERE NOT e.is_locked AND (e.scrape_next_retry_at IS NULL OR e.scrape_next_retry_at <= NOW())
           ORDER BY i.item_id
           ON CONFLICT (item_id) DO UPDATE SET
               name = EXCLUDED.name, item_type = EXCLUDED.item_type,
               production_year = EXCLUDED.production_year, media_path = EXCLUDED.media_path,
               nfo_path = EXCLUDED.nfo_path, image_paths = EXCLUDED.image_paths,
               force_title_search = EXCLUDED.force_title_search OR q.force_title_search,
               is_new = EXCLUDED.is_new OR q.is_new, updated_at = NOW()"#,
    )
    .bind(Json(items))
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn list_due_scrape_queue_items(
    pool: &PgPool,
    limit: i64,
) -> AppResult<Vec<ScrapeQueueItem>> {
    list_due_scrapes_excluding_libraries(pool, limit, &[]).await
}

pub async fn list_due_scrapes_excluding_libraries(
    pool: &PgPool,
    limit: i64,
    busy: &[i64],
) -> AppResult<Vec<ScrapeQueueItem>> {
    Ok(sqlx::query_as(
        "SELECT q.* FROM metadata_scrape_queue q
         JOIN media_versions v ON v.id = q.item_id
         JOIN media_entities e ON e.id = v.entity_id
         WHERE q.next_retry_at <= NOW() AND q.library_id <> ALL($2)
           AND (e.scrape_next_retry_at IS NULL OR e.scrape_next_retry_at <= NOW())
         ORDER BY q.next_retry_at, q.library_id, q.item_id LIMIT $1",
    )
    .bind(limit.clamp(0, 1000))
    .bind(busy)
    .fetch_all(pool)
    .await?)
}

/// Recheck after waiting on the concurrency gate. A manual refresh may
/// already have completed the queued version or deferred its entity.
pub async fn scrape_queue_item_due(pool: &PgPool, item_id: i64) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM metadata_scrape_queue q
             JOIN media_versions v ON v.id = q.item_id
             JOIN media_entities e ON e.id = v.entity_id
             WHERE q.item_id = $1 AND q.next_retry_at <= NOW()
               AND (e.scrape_next_retry_at IS NULL OR e.scrape_next_retry_at <= NOW())
         )",
    )
    .bind(item_id)
    .fetch_one(pool)
    .await?)
}

pub async fn complete_scrape_queue_item<'e>(
    pool: impl Executor<'e, Database = Postgres>,
    item_id: i64,
) -> AppResult<()> {
    sqlx::query("DELETE FROM metadata_scrape_queue WHERE item_id = $1")
        .bind(item_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn defer_scrape_queue_item<'e>(
    pool: impl Executor<'e, Database = Postgres>,
    item_id: i64,
    max_attempts: i32,
    next_retry_at: DateTime<Utc>,
    error: &str,
) -> AppResult<()> {
    sqlx::query(
        "WITH expired AS (
             DELETE FROM metadata_scrape_queue WHERE item_id = $1 AND attempts + 1 >= $2
         )
         UPDATE metadata_scrape_queue SET attempts = attempts + 1, next_retry_at = $3,
                last_error = $4, updated_at = NOW()
         WHERE item_id = $1 AND attempts + 1 < $2",
    )
    .bind(item_id)
    .bind(max_attempts)
    .bind(next_retry_at)
    .bind(sanitize_scrape_error(error))
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn count_pending_scrape_queue(pool: &PgPool) -> AppResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_scrape_queue")
            .fetch_one(pool)
            .await?,
    )
}

/// Returns seconds until the earliest queued scrape item becomes due according
/// to PostgreSQL's own clock, or `None` when the queue is empty.
pub async fn next_due_delay_secs(pool: &PgPool) -> AppResult<Option<f64>> {
    let delay_secs = sqlx::query_scalar::<_, Option<f64>>(
        r#"SELECT EXTRACT(EPOCH FROM (
               MIN(GREATEST(q.next_retry_at, COALESCE(e.scrape_next_retry_at, q.next_retry_at)))
               - NOW()
           ))::double precision
           FROM metadata_scrape_queue q
           JOIN media_versions v ON v.id = q.item_id
           JOIN media_entities e ON e.id = v.entity_id"#,
    )
    .fetch_one(pool)
    .await?;
    Ok(delay_secs)
}

pub enum ScrapeResult<'a> {
    Ok,
    NoMatch,
    Failed(&'a str),
    Locked,
}

// One initial attempt followed by up to five retries.
const MAX_ATTEMPTS: i32 = 6;

fn retry_delay(attempts: Option<i32>, previous_minutes: Option<i64>) -> Duration {
    const MINUTES: [i64; 5] = [5, 15, 60, 360, 1440];
    // Manual and catch-up attempts may have no queued version. Their last
    // failed interval still identifies the next step until an explicit reset.
    let index = match attempts {
        Some(n) => n.max(0) as usize,
        None => MINUTES.partition_point(|&delay| delay <= previous_minutes.unwrap_or_default()),
    };
    Duration::minutes(MINUTES.get(index).copied().unwrap_or(1440))
}

/// Resolve the version again after identification or deduplication. Persist
/// history and acknowledge the job together so a crash cannot split them.
pub async fn finish_scrape_attempt(
    pool: &PgPool,
    item_id: i64,
    result: ScrapeResult<'_>,
) -> AppResult<()> {
    if matches!(result, ScrapeResult::Locked) {
        return complete_scrape_queue_item(pool, item_id).await;
    }
    let mut tx = pool.begin().await?;
    let target: Option<(i64, DateTime<Utc>, Option<i64>)> = sqlx::query_as(
        "SELECT e.id, NOW(), CASE WHEN e.scrape_status = 'failed' THEN
                EXTRACT(EPOCH FROM e.scrape_next_retry_at - e.scrape_attempted_at)::bigint / 60 END
         FROM media_versions v JOIN media_entities e ON e.id = v.entity_id
         WHERE v.id = $1 FOR UPDATE OF e",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((entity_id, now, previous_minutes)) = target else {
        return Ok(());
    };
    if let ScrapeResult::Failed(error) = result {
        let attempts = sqlx::query_scalar::<_, i32>(
            "SELECT attempts FROM metadata_scrape_queue WHERE item_id = $1 FOR UPDATE",
        )
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await?;
        let retry = now + retry_delay(attempts, previous_minutes);
        record_scrape_outcome(&mut *tx, entity_id, "failed", Some(error), Some(retry)).await?;
        defer_scrape_queue_item(&mut *tx, item_id, MAX_ATTEMPTS, retry, error).await?;
    } else {
        let (status, retry) = if matches!(result, ScrapeResult::NoMatch) {
            ("no_match", Some(now + Duration::hours(24)))
        } else {
            ("ok", None)
        };
        record_scrape_outcome(&mut *tx, entity_id, status, None, retry).await?;
        complete_scrape_queue_item(&mut *tx, item_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum MetadataIssue {
    Unmatched,
    NoMatch,
    Failed,
    MissingOverview,
}

impl MetadataIssue {
    pub(super) fn predicate(self) -> &'static str {
        match self {
            Self::Unmatched => {
                r#" AND NOT EXISTS (
                    SELECT FROM jsonb_each(
                        CASE WHEN jsonb_typeof(media_items.provider_ids) = 'object'
                             THEN media_items.provider_ids ELSE '{}'::jsonb END
                    ) p
                    WHERE lower(p.key) IN ('tmdb', 'tvdb', 'imdb', 'bangumi')
                      AND jsonb_typeof(p.value) IN ('number', 'string')
                      AND (p.value #>> '{}') ~ '[^[:space:]]'
                )"#
            }
            Self::NoMatch => " AND media_items.scrape_status = 'no_match'",
            Self::Failed => " AND media_items.scrape_status = 'failed'",
            Self::MissingOverview => " AND COALESCE(media_items.overview, '') !~ '[^[:space:]]'",
        }
    }
}

/// Counts use the same library scope as RetryFailed, independent of the page.
pub async fn scrape_counts(pool: &PgPool, library_id: Option<i64>) -> AppResult<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM metadata_scrape_queue
                 WHERE $1::bigint IS NULL OR library_id = $1),
                COUNT(*) FILTER (WHERE scrape_status = 'failed'),
                COUNT(*) FILTER (WHERE scrape_status = 'no_match')
         FROM media_entities
         WHERE scrape_status IN ('failed', 'no_match') AND NOT is_locked
           AND primary_version_id IS NOT NULL AND type IN ('Movie','Series','Season','Episode')
           AND ($1::bigint IS NULL OR library_id = $1)",
    )
    .bind(library_id)
    .fetch_one(pool)
    .await?)
}

/// Explicit admin retries bypass backoff and start a fresh retry budget.
/// Keep any discovered local companions on an already pending version.
pub async fn retry_failed_scrapes(
    pool: &PgPool,
    library_id: Option<i64>,
    status: Option<&str>,
) -> AppResult<u64> {
    let result = sqlx::query(
        r#"WITH candidates AS (
               UPDATE media_entities SET scrape_next_retry_at = NULL
               WHERE scrape_status IN ('failed', 'no_match') AND NOT is_locked
                 AND primary_version_id IS NOT NULL AND type IN ('Movie','Series','Season','Episode')
                 AND ($1::bigint IS NULL OR library_id = $1)
                 AND ($2::text IS NULL OR scrape_status = $2)
               RETURNING primary_version_id, library_id, type, name, production_year
           )
           INSERT INTO metadata_scrape_queue
               (item_id, library_id, item_type, name, production_year, media_path)
           SELECT v.id, e.library_id, e.type, e.name, e.production_year, v.path
           FROM candidates e JOIN media_versions v ON v.id = e.primary_version_id
           ORDER BY v.id
           ON CONFLICT (item_id) DO UPDATE SET
               attempts = 0, next_retry_at = NOW(), last_error = NULL,
               name = EXCLUDED.name, production_year = EXCLUDED.production_year,
               media_path = EXCLUDED.media_path, updated_at = NOW()"#,
    )
    .bind(library_id)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_delays_grow_to_one_day_with_or_without_a_queue_entry() {
        let mut previous = None;
        for (attempts, minutes) in (0..).zip([5, 15, 60, 360, 1440, 1440]) {
            let expected = Duration::minutes(minutes);
            assert_eq!(retry_delay(Some(attempts), None), expected);
            assert_eq!(retry_delay(None, previous), expected);
            previous = Some(minutes);
        }
        assert_eq!(retry_delay(Some(0), previous), Duration::minutes(5));
    }

    #[test]
    fn unmatched_issue_predicate_recognizes_bangumi_provider_id() {
        assert!(MetadataIssue::Unmatched.predicate().contains("'bangumi'"));
    }
}
