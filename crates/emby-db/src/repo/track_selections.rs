//! Repository for user_track_selections table.
//! Stores per-user semantic audio/subtitle track memory scoped to item or series.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserTrackSelectionRow {
    pub scope_type: String,
    pub scope_id: i64,
    pub track_type: String,
    pub selection: Value,
    pub updated_at: DateTime<Utc>,
}

/// Upserts a remembered track selection for the item scope and, when present,
/// its parent series scope in a single statement.
pub async fn upsert_for_item_and_series(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    series_id: Option<i64>,
    track_type: &str,
    selection: &Value,
) -> AppResult<()> {
    let mut scope_types = Vec::with_capacity(2);
    let mut scope_ids = Vec::with_capacity(2);
    scope_types.push("item");
    scope_ids.push(item_id);
    if let Some(sid) = series_id {
        scope_types.push("series");
        scope_ids.push(sid);
    }

    sqlx::query(
        r#"INSERT INTO user_track_selections
               (user_id, scope_type, scope_id, track_type, selection, updated_at)
           SELECT $1, scopes.scope_type, scopes.scope_id, $4, $5, NOW()
           FROM UNNEST($2::text[], $3::bigint[]) AS scopes(scope_type, scope_id)
           ON CONFLICT (user_id, scope_type, scope_id, track_type)
           DO UPDATE SET
               selection = EXCLUDED.selection,
               updated_at = NOW()"#,
    )
    .bind(user_id)
    .bind(&scope_types)
    .bind(&scope_ids)
    .bind(track_type)
    .bind(selection)
    .execute(pool)
    .await?;
    Ok(())
}

/// Loads remembered audio and subtitle track selections for an item and
/// optionally its parent series.
pub async fn get_for_playback(
    pool: &PgPool,
    user_id: Uuid,
    item_id: i64,
    series_id: Option<i64>,
) -> AppResult<Vec<UserTrackSelectionRow>> {
    let rows = if let Some(series_id) = series_id {
        sqlx::query_as(
            r#"SELECT scope_type, scope_id, track_type, selection, updated_at
               FROM user_track_selections
               WHERE user_id = $1
                 AND (
                     (scope_type = 'item' AND scope_id = $2)
                     OR (scope_type = 'series' AND scope_id = $3)
                 )"#,
        )
        .bind(user_id)
        .bind(item_id)
        .bind(series_id)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as(
            r#"SELECT scope_type, scope_id, track_type, selection, updated_at
               FROM user_track_selections
               WHERE user_id = $1
                 AND scope_type = 'item'
                 AND scope_id = $2"#,
        )
        .bind(user_id)
        .bind(item_id)
        .fetch_all(pool)
        .await?
    };
    Ok(rows)
}

/// Deletes remembered track selections for a user, optionally restricted to a
/// specific track type (`"audio"` or `"subtitle"`).
pub async fn delete_for_user(
    pool: &PgPool,
    user_id: Uuid,
    track_type: Option<&str>,
) -> AppResult<u64> {
    let result = if let Some(track_type) = track_type {
        sqlx::query("DELETE FROM user_track_selections WHERE user_id = $1 AND track_type = $2")
            .bind(user_id)
            .bind(track_type)
            .execute(pool)
            .await?
    } else {
        sqlx::query("DELETE FROM user_track_selections WHERE user_id = $1")
            .bind(user_id)
            .execute(pool)
            .await?
    };
    Ok(result.rows_affected())
}
