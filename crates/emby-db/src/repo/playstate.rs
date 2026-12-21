//! Repository for user_item_data table.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::models::UserItemDataRow;

const SELECT_COLS: &str = "user_id, item_id, playback_position_ticks, play_count, is_favorite, played, last_played_date, rating, hide_from_resume";

pub async fn get(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
) -> AppResult<Option<UserItemDataRow>> {
    let row = sqlx::query_as::<_, UserItemDataRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM user_item_data WHERE user_id = $1 AND item_id = $2"
    ))
    .bind(user_id)
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_all_for_user(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<UserItemDataRow>> {
    let rows = sqlx::query_as::<_, UserItemDataRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM user_item_data WHERE user_id = $1"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Returns the most recently played items for recommendation-style views.
///
/// Keep this separate from `get_all_for_user`: recommendation requests must
/// not materialize a user's entire playback history before selecting a few
/// candidate people. The `(user_id, last_played_date DESC)` index supports
/// this query directly.
pub async fn get_recently_played_for_user(
    pool: &PgPool,
    user_id: Uuid,
    limit: i64,
) -> AppResult<Vec<UserItemDataRow>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, UserItemDataRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM user_item_data \
         WHERE user_id = $1 AND last_played_date IS NOT NULL \
         ORDER BY last_played_date DESC LIMIT $2"
    ))
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Loads playback state for a page of Emby public media IDs in one query.
///
/// List endpoints expose decimal public IDs while `user_item_data` references
/// internal version UUIDs. Joining the mapping here avoids resolving and
/// querying every item independently.
pub async fn get_for_user_and_public_ids(
    pool: &PgPool,
    user_id: Uuid,
    public_ids: &[i64],
) -> AppResult<HashMap<i64, UserItemDataRow>> {
    if public_ids.is_empty() {
        return Ok(HashMap::new());
    }

    #[derive(sqlx::FromRow)]
    struct Row {
        public_id: i64,
        user_id: Uuid,
        item_id: Uuid,
        playback_position_ticks: i64,
        play_count: i32,
        is_favorite: bool,
        played: bool,
        last_played_date: Option<DateTime<Utc>>,
        rating: Option<f32>,
        hide_from_resume: bool,
    }

    let rows = sqlx::query_as::<_, Row>(
        r#"SELECT version.public_id, data.user_id, data.item_id,
                  data.playback_position_ticks, data.play_count, data.is_favorite,
                  data.played, data.last_played_date, data.rating, data.hide_from_resume
           FROM user_item_data data
           JOIN media_versions version ON version.id = data.item_id
           WHERE data.user_id = $1 AND version.public_id = ANY($2)"#,
    )
    .bind(user_id)
    .bind(public_ids)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.public_id,
                UserItemDataRow {
                    user_id: row.user_id,
                    item_id: row.item_id,
                    playback_position_ticks: row.playback_position_ticks,
                    play_count: row.play_count,
                    is_favorite: row.is_favorite,
                    played: row.played,
                    last_played_date: row.last_played_date,
                    rating: row.rating,
                    hide_from_resume: row.hide_from_resume,
                },
            )
        })
        .collect())
}

/// Copies persisted media state when an administrator creates a user with the
/// `UserData` copy option.
pub async fn copy_for_user(
    pool: &PgPool,
    source_user_id: Uuid,
    target_user_id: Uuid,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, item_id, playback_position_ticks, play_count,
                is_favorite, played, last_played_date, rating, hide_from_resume
            )
            SELECT $2, item_id, playback_position_ticks, play_count,
                   is_favorite, played, last_played_date, rating, hide_from_resume
            FROM user_item_data
            WHERE user_id = $1"#,
    )
    .bind(source_user_id)
    .bind(target_user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Applies the fields Emby persists from a direct `UserData` edit without
/// creating or clearing playback history.
pub async fn update_from_user_data(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    position_ticks: i64,
    played: bool,
    play_count: Option<i32>,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, item_id, playback_position_ticks, play_count, played
           ) VALUES ($1,$2,$3,COALESCE($5, 0),$4)
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               playback_position_ticks = $3,
               played = $4,
               play_count = COALESCE($5, user_item_data.play_count)"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(position_ticks)
    .bind(played)
    .bind(play_count)
    .execute(pool)
    .await?;
    Ok(())
}

/// Persists the latest resumable position reported by a playback session.
///
/// This does not increment play count: clients can send many progress reports
/// during one play. Starting another play of an item previously marked watched
/// makes it resumable again as soon as the position advances.
pub async fn record_playback_progress(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    position_ticks: i64,
    run_time_ticks: Option<i64>,
    played_to_completion: Option<bool>,
    reported_at: DateTime<Utc>,
) -> AppResult<()> {
    let Some((position_ticks, played)) =
        normalized_playback_state(position_ticks, run_time_ticks, played_to_completion)
    else {
        return Ok(());
    };
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, item_id, playback_position_ticks, played,
                playback_position_updated_at
           ) VALUES ($1,$2,$3,$4,$5)
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               playback_position_ticks = EXCLUDED.playback_position_ticks,
               played = EXCLUDED.played,
               playback_position_updated_at = EXCLUDED.playback_position_updated_at
           WHERE user_item_data.playback_position_updated_at IS NULL
              OR EXCLUDED.playback_position_updated_at >= user_item_data.playback_position_updated_at"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(position_ticks)
    .bind(played)
    .bind(reported_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Batch form of [`record_playback_progress`] for the smoothed background
/// writer. Only a session that is still playing the reported item may update
/// resume state, preventing a delayed heartbeat from undoing a synchronous
/// stop or applying to the next item in the same client session.
pub async fn record_playback_progress_batch(
    pool: &PgPool,
    updates: &[(
        String,
        Uuid,
        Uuid,
        i64,
        Option<i64>,
        Option<bool>,
        DateTime<Utc>,
    )],
) -> AppResult<Vec<Uuid>> {
    if updates.is_empty() {
        return Ok(Vec::new());
    }

    let updates: Vec<_> = updates
        .iter()
        .filter_map(
            |(session_id, user_id, item_id, position, runtime, completion, reported_at)| {
                normalized_playback_state(*position, *runtime, *completion).map(
                    |(position, played)| {
                        (session_id, user_id, item_id, position, played, reported_at)
                    },
                )
            },
        )
        .collect();
    if updates.is_empty() {
        return Ok(Vec::new());
    }

    let session_ids: Vec<String> = updates
        .iter()
        .map(|(session_id, _, _, _, _, _)| (*session_id).clone())
        .collect();
    let user_ids: Vec<Uuid> = updates
        .iter()
        .map(|(_, user_id, _, _, _, _)| **user_id)
        .collect();
    let item_ids: Vec<Uuid> = updates
        .iter()
        .map(|(_, _, item_id, _, _, _)| **item_id)
        .collect();
    let positions: Vec<i64> = updates
        .iter()
        .map(|(_, _, _, position_ticks, _, _)| *position_ticks)
        .collect();
    let played: Vec<bool> = updates
        .iter()
        .map(|(_, _, _, _, played, _)| *played)
        .collect();
    let reported_at: Vec<DateTime<Utc>> = updates
        .iter()
        .map(|(_, _, _, _, _, reported_at)| **reported_at)
        .collect();

    let affected_users = sqlx::query_scalar::<_, Uuid>(
        r#"WITH incoming AS (
                SELECT *
                FROM UNNEST($1::text[], $2::uuid[], $3::uuid[], $4::bigint[], $5::boolean[], $6::timestamptz[])
                    AS update(session_id, user_id, item_id, position_ticks, played, reported_at)
            ), valid AS (
                SELECT DISTINCT ON (update.user_id, update.item_id)
                       update.user_id, update.item_id, update.position_ticks,
                       update.played, update.reported_at
                FROM incoming AS update
                JOIN sessions AS session
                  ON session.id = update.session_id
                 AND session.user_id = update.user_id
                 AND session.now_playing_item_id = update.item_id
                ORDER BY update.user_id, update.item_id,
                         update.reported_at DESC, update.session_id
            ), persisted AS (
                INSERT INTO user_item_data (
                    user_id, item_id, playback_position_ticks, played,
                    playback_position_updated_at
                )
                SELECT user_id, item_id, position_ticks, played, reported_at
                FROM valid
                ON CONFLICT (user_id, item_id) DO UPDATE SET
                    playback_position_ticks = EXCLUDED.playback_position_ticks,
                    played = EXCLUDED.played,
                    playback_position_updated_at = EXCLUDED.playback_position_updated_at
                WHERE user_item_data.playback_position_updated_at IS NULL
                   OR EXCLUDED.playback_position_updated_at >= user_item_data.playback_position_updated_at
                RETURNING user_id
            )
            SELECT DISTINCT user_id FROM persisted"#,
    )
    .bind(session_ids)
    .bind(user_ids)
    .bind(item_ids)
    .bind(positions)
    .bind(played)
    .bind(reported_at)
    .fetch_all(pool)
    .await?;
    Ok(affected_users)
}

const TICKS_PER_SECOND: i64 = 10_000_000;
const MIN_RESUME_DURATION_SECONDS: i64 = 120;
// A percentage-based threshold makes the required position grow with the
// episode length.  In practice it discards useful positions on long episodes
// (for example, 38 seconds is below 2% of a 48-minute episode).  Keep only a
// small absolute guard against accidental opens instead.
const MIN_RESUME_POSITION_SECONDS: i64 = 10;
// Emby retains a resume point at exactly 90% and marks completion only after
// crossing the configured boundary.
const MAX_RESUME_PERCENT: i128 = 90;

fn normalized_playback_state(
    position_ticks: i64,
    run_time_ticks: Option<i64>,
    played_to_completion: Option<bool>,
) -> Option<(i64, bool)> {
    if played_to_completion == Some(true) {
        return Some((0, true));
    }
    if position_ticks <= 0 {
        return None;
    }
    let Some(runtime) = run_time_ticks.filter(|runtime| *runtime > 0) else {
        return Some((position_ticks, false));
    };
    let percentage_numerator = i128::from(position_ticks) * 100;
    let runtime = i128::from(runtime);
    if percentage_numerator > runtime * MAX_RESUME_PERCENT {
        return Some((0, true));
    }
    if position_ticks <= MIN_RESUME_POSITION_SECONDS * TICKS_PER_SECOND {
        return None;
    }
    // Emby's minimum-duration option controls whether a short item can keep a
    // resume position. Completion still wins above; unknown runtimes retain
    // the explicit client position.
    if runtime < i128::from(MIN_RESUME_DURATION_SECONDS * TICKS_PER_SECOND) {
        return None;
    }
    Some((position_ticks, false))
}

/// Records the side effects Emby applies when the legacy
/// `/Users/{UserId}/PlayingItems/{Id}` endpoint begins a play.  It is not the
/// same operation as marking an item played: it preserves both the existing
/// resume position and `Played` flag while incrementing the play count.
pub async fn record_playback_started(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    started_at: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, item_id, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at
           ) VALUES ($1,$2,0,FALSE,1,$3,$3)
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               play_count = user_item_data.play_count + 1,
               last_played_date = $3,
               playback_position_updated_at = $3"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(started_at)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_played(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    played_date: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, item_id, playback_position_ticks, played, play_count, last_played_date
           ) VALUES ($1,$2,0,TRUE,1,$3)
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               played = TRUE,
               playback_position_ticks = 0,
               play_count = GREATEST(user_item_data.play_count, 1),
               last_played_date = $3"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(played_date)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_unplayed(pool: &PgPool, user_id: Uuid, item_id: Uuid) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, item_id, played, playback_position_ticks)
           VALUES ($1,$2,FALSE,0)
           ON CONFLICT (user_id, item_id) DO UPDATE SET
               played = FALSE,
               playback_position_ticks = 0,
               play_count = 0,
               last_played_date = NULL"#,
    )
    .bind(user_id)
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    is_favorite: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, item_id, is_favorite)
           VALUES ($1,$2,$3)
           ON CONFLICT (user_id, item_id) DO UPDATE SET is_favorite = $3"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(is_favorite)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn set_rating(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    rating: Option<f32>,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, item_id, rating)
           VALUES ($1,$2,$3)
           ON CONFLICT (user_id, item_id) DO UPDATE SET rating = $3"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(rating)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::normalized_playback_state;

    const RUNTIME: i64 = 10_000_000_000;

    #[test]
    fn playback_resume_thresholds_use_an_absolute_minimum_position() {
        assert_eq!(
            normalized_playback_state(RUNTIME / 100, Some(RUNTIME), None),
            None
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 2 / 100, Some(RUNTIME), None),
            Some((RUNTIME * 2 / 100, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME / 10, Some(RUNTIME), None),
            Some((RUNTIME / 10, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 90 / 100, Some(RUNTIME), None),
            Some((RUNTIME * 90 / 100, false))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 95 / 100, Some(RUNTIME), None),
            Some((0, true))
        );
        assert_eq!(
            normalized_playback_state(RUNTIME * 2 / 100 + 1, Some(RUNTIME), None),
            Some((RUNTIME * 2 / 100 + 1, false))
        );

        let forty_eight_minutes = 48 * 60 * 10_000_000;
        let thirty_eight_seconds = 38 * 10_000_000;
        assert_eq!(
            normalized_playback_state(thirty_eight_seconds, Some(forty_eight_minutes), None),
            Some((thirty_eight_seconds, false))
        );
    }

    #[test]
    fn playback_completion_flag_and_unknown_runtime_are_supported() {
        assert_eq!(
            normalized_playback_state(1, Some(RUNTIME), Some(true)),
            Some((0, true))
        );
        assert_eq!(normalized_playback_state(50, None, None), Some((50, false)));
    }

    #[test]
    fn short_videos_do_not_create_resume_positions() {
        let short_runtime = 60 * 10_000_000;
        assert_eq!(
            normalized_playback_state(short_runtime / 2, Some(short_runtime), None),
            None
        );
    }
}

/// Stores Emby's internal resume-list visibility flag without changing any
/// playback fields exposed through `UserItemDataDto`.
pub async fn set_hide_from_resume(
    pool: &PgPool,
    user_id: Uuid,
    item_id: Uuid,
    hide: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_item_data (user_id, item_id, hide_from_resume)
           VALUES ($1,$2,$3)
           ON CONFLICT (user_id, item_id) DO UPDATE SET hide_from_resume = $3"#,
    )
    .bind(user_id)
    .bind(item_id)
    .bind(hide)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_resume_items(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT item_id FROM user_item_data
           WHERE user_id=$1
             AND playback_position_ticks > 0
             AND played = FALSE
             AND last_played_date IS NOT NULL
             AND hide_from_resume = FALSE
           ORDER BY last_played_date DESC NULLS LAST"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Reads one page of resumable items after applying the user's library and
/// parental-rating visibility policy in PostgreSQL.  Resume lists can grow
/// very large for long-lived accounts, so callers must not materialize every
/// playback-state row merely to return a small page.
#[allow(clippy::too_many_arguments)]
pub async fn get_resume_item_page(
    pool: &PgPool,
    user_id: Uuid,
    library_ids: &[Uuid],
    parent_id: Option<Uuid>,
    include_item_types: Option<&[String]>,
    parental_rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<Vec<crate::models::MediaItemRow>> {
    if library_ids.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }

    let rating_expression = crate::repo::items::inherited_parental_rating_value_sql("media_items");
    let sql = format!(
        r#"SELECT {}
           FROM user_item_data data
           JOIN media_versions version ON version.id = data.item_id
           JOIN media_entities media_items ON media_items.id = version.entity_id
           WHERE data.user_id = $1
             AND data.playback_position_ticks > 0
             AND data.played = FALSE
             AND data.last_played_date IS NOT NULL
             AND data.hide_from_resume = FALSE
             AND media_items.library_id = ANY($2)
             AND ($3::UUID IS NULL OR media_items.library_id = $3 OR media_items.parent_id = $3 OR media_items.series_id = $3 OR media_items.season_id = $3)
             AND ($4::TEXT[] IS NULL OR LOWER(media_items.type) = ANY($4))
             AND ($5::INTEGER IS NULL OR ($5::INTEGER >= 0 AND ({rating_expression}) <= $5))
           ORDER BY data.last_played_date DESC NULLS LAST, version.id ASC
           OFFSET $6 LIMIT $7"#,
        crate::repo::items::media_item_select_cols(),
    );
    let rows = sqlx::query_as::<_, crate::models::MediaItemRow>(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(library_ids.to_vec())
        .bind(parent_id)
        .bind(include_item_types)
        .bind(parental_rating_limit)
        .bind(start_index.max(0))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Counts the same visible resume scope as [`get_resume_item_page`].  Keep
/// this separate so `EnableTotalRecordCount=false` can avoid an unnecessary
/// full count on large histories.
pub async fn count_resume_items(
    pool: &PgPool,
    user_id: Uuid,
    library_ids: &[Uuid],
    parent_id: Option<Uuid>,
    include_item_types: Option<&[String]>,
    parental_rating_limit: Option<i32>,
) -> AppResult<i64> {
    if library_ids.is_empty() {
        return Ok(0);
    }

    let rating_expression = crate::repo::items::inherited_parental_rating_value_sql("media_items");
    let sql = format!(
        r#"SELECT COUNT(*)
           FROM user_item_data data
           JOIN media_versions version ON version.id = data.item_id
           JOIN media_entities media_items ON media_items.id = version.entity_id
           WHERE data.user_id = $1
             AND data.playback_position_ticks > 0
             AND data.played = FALSE
             AND data.last_played_date IS NOT NULL
             AND data.hide_from_resume = FALSE
             AND media_items.library_id = ANY($2)
             AND ($3::UUID IS NULL OR media_items.library_id = $3 OR media_items.parent_id = $3 OR media_items.series_id = $3 OR media_items.season_id = $3)
             AND ($4::TEXT[] IS NULL OR LOWER(media_items.type) = ANY($4))
             AND ($5::INTEGER IS NULL OR ($5::INTEGER >= 0 AND ({rating_expression}) <= $5))"#,
    );
    let total = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
        .bind(user_id)
        .bind(library_ids.to_vec())
        .bind(parent_id)
        .bind(include_item_types)
        .bind(parental_rating_limit)
        .fetch_one(pool)
        .await?;
    Ok(total)
}

pub async fn get_played_item_ids(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT item_id FROM user_item_data WHERE user_id=$1 AND played=TRUE")
            .bind(user_id)
            .fetch_all(pool)
            .await?;
    Ok(ids)
}

pub async fn get_favorite_item_ids(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT item_id FROM user_item_data WHERE user_id=$1 AND is_favorite=TRUE",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}
