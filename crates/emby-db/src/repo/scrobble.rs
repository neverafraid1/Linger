//! PostgreSQL repository for Trakt & DuckLog per-user bindings and sync state.

use crate::models::UserScrobbleAccountRow;
use crate::repo::user_data_key::resolve_version_data_keys_locked;
use crate::repo::{normalize_policy_tags, policy_filter_sql};
use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::{FromRow, PgPool};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ScrobbleAccountOptionsUpdate {
    pub enabled: bool,
    pub scrobble_enabled: bool,
    pub sync_manual_playstate: bool,
    pub sync_favorites: bool,
    pub sync_collection: bool,
    pub import_watched_enabled: bool,
    pub import_playback_progress: bool,
    pub skip_unwatched_import: bool,
    pub excluded_library_ids: Vec<i64>,
}

/// Resolved media target for real-time scrobble / manual playstate / favorite delivery.
#[derive(Debug, Clone, FromRow)]
pub struct ScrobbleMediaTarget {
    pub version_id: i64,
    pub entity_type: String,
    pub library_id: i64,
    pub data_key: String,
    pub name: String,
    pub production_year: Option<i32>,
    pub provider_ids: JsonValue,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub series_name: Option<String>,
    pub series_year: Option<i32>,
    pub series_provider_ids: Option<JsonValue>,
    pub run_time_ticks: Option<i64>,
}

/// Deduplicated local movie candidate for Pull/Push synchronization.
#[derive(Debug, Clone, FromRow)]
pub struct SyncableMovieRow {
    pub version_id: i64,
    pub library_id: i64,
    pub data_key: String,
    pub name: String,
    pub production_year: Option<i32>,
    pub provider_ids: JsonValue,
    pub run_time_ticks: Option<i64>,
    pub played: bool,
    pub play_count: i32,
    pub last_played_date: Option<DateTime<Utc>>,
    pub playback_position_ticks: i64,
    pub playback_position_updated_at: Option<DateTime<Utc>>,
}

/// Deduplicated local episode candidate for Pull/Push synchronization.
#[derive(Debug, Clone, FromRow)]
pub struct SyncableEpisodeRow {
    pub version_id: i64,
    pub library_id: i64,
    pub data_key: String,
    pub name: String,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub series_name: Option<String>,
    pub series_year: Option<i32>,
    pub series_provider_ids: Option<JsonValue>,
    pub episode_provider_ids: JsonValue,
    pub run_time_ticks: Option<i64>,
    pub played: bool,
    pub play_count: i32,
    pub last_played_date: Option<DateTime<Utc>>,
    pub playback_position_ticks: i64,
    pub playback_position_updated_at: Option<DateTime<Utc>>,
}

/// Deduplicated local series candidate (e.g. Trakt Collection diff).
#[derive(Debug, Clone, FromRow)]
pub struct SyncableSeriesRow {
    pub version_id: i64,
    pub library_id: i64,
    pub data_key: String,
    pub name: String,
    pub production_year: Option<i32>,
    pub provider_ids: JsonValue,
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedUpdate {
    pub version_id: i64,
    pub watched_at: DateTime<Utc>,
    pub plays: i32,
}

#[derive(Debug, Clone)]
pub struct RemoteResumeUpdate {
    pub version_id: i64,
    pub position_ticks: i64,
    pub paused_at: DateTime<Utc>,
}

const ACCOUNT_SELECT_COLS: &str = r#"
    user_id, provider, enabled, remote_username, access_token, refresh_token,
    token_expires_at, scrobble_enabled, sync_manual_playstate, sync_favorites,
    sync_collection, import_watched_enabled, import_playback_progress,
    skip_unwatched_import, excluded_library_ids, binding_version, last_activities,
    last_etags, last_sync_at, last_error, created_at, updated_at
"#;

pub async fn get(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
) -> AppResult<Option<UserScrobbleAccountRow>> {
    let sql = trusted_sql!(
        "SELECT {ACCOUNT_SELECT_COLS} FROM user_scrobble_accounts WHERE user_id = $1 AND provider = $2"
    );
    let row = sqlx::query_as(sql)
        .bind(user_id)
        .bind(provider)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Lists all enabled accounts whose owning Linlang user is NOT disabled.
pub async fn list_enabled_active(pool: &PgPool) -> AppResult<Vec<UserScrobbleAccountRow>> {
    let sql = trusted_sql!(
        "SELECT a.user_id, a.provider, a.enabled, a.remote_username, a.access_token, a.refresh_token,
                a.token_expires_at, a.scrobble_enabled, a.sync_manual_playstate, a.sync_favorites,
                a.sync_collection, a.import_watched_enabled, a.import_playback_progress,
                a.skip_unwatched_import, a.excluded_library_ids, a.binding_version, a.last_activities,
                a.last_etags, a.last_sync_at, a.last_error, a.created_at, a.updated_at
           FROM user_scrobble_accounts a
           JOIN users u ON u.id = a.user_id
          WHERE a.enabled = TRUE
            AND u.is_disabled = FALSE
            AND COALESCE((u.policy->>'IsDisabled')::boolean, FALSE) = FALSE
          ORDER BY a.user_id, a.provider"
    );
    let rows = sqlx::query_as(sql).fetch_all(pool).await?;
    Ok(rows)
}

pub async fn list_active_user_ids(pool: &PgPool) -> AppResult<Vec<Uuid>> {
    let rows: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT DISTINCT a.user_id
             FROM user_scrobble_accounts a
             JOIN users u ON u.id = a.user_id
            WHERE a.enabled = TRUE
              AND u.is_disabled = FALSE
              AND COALESCE((u.policy->>'IsDisabled')::boolean, FALSE) = FALSE"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Lists all enabled accounts for a specific provider whose owning Linlang user is NOT disabled.
pub async fn list_enabled_active_by_provider(
    pool: &PgPool,
    provider: &str,
) -> AppResult<Vec<UserScrobbleAccountRow>> {
    let sql = trusted_sql!(
        "SELECT a.user_id, a.provider, a.enabled, a.remote_username, a.access_token, a.refresh_token,
                a.token_expires_at, a.scrobble_enabled, a.sync_manual_playstate, a.sync_favorites,
                a.sync_collection, a.import_watched_enabled, a.import_playback_progress,
                a.skip_unwatched_import, a.excluded_library_ids, a.binding_version, a.last_activities,
                a.last_etags, a.last_sync_at, a.last_error, a.created_at, a.updated_at
           FROM user_scrobble_accounts a
           JOIN users u ON u.id = a.user_id
          WHERE a.provider = $1
            AND a.enabled = TRUE
            AND u.is_disabled = FALSE
            AND COALESCE((u.policy->>'IsDisabled')::boolean, FALSE) = FALSE
          ORDER BY a.user_id"
    );
    let rows = sqlx::query_as(sql).bind(provider).fetch_all(pool).await?;
    Ok(rows)
}

/// Inserts or updates OAuth tokens on initial connect or re-authorization.
/// Preserves existing user sync toggles while re-enabling the account and
/// clearing incremental sync cursors (`last_activities` / `last_etags`) so
/// the next pull cleanly matches the newly bound remote account.
pub async fn upsert_tokens(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    remote_username: Option<&str>,
    access_token: &str,
    refresh_token: &str,
    token_expires_at: DateTime<Utc>,
) -> AppResult<UserScrobbleAccountRow> {
    let sql = trusted_sql!(
        "INSERT INTO user_scrobble_accounts (
             user_id, provider, enabled, remote_username, access_token,
             refresh_token, token_expires_at, last_activities, last_etags,
             last_error, updated_at
         )
         VALUES ($1, $2, TRUE, $3, $4, $5, $6, '{{}}'::jsonb, '{{}}'::jsonb, NULL, NOW())
         ON CONFLICT (user_id, provider) DO UPDATE SET
             enabled = TRUE,
             remote_username = EXCLUDED.remote_username,
             access_token = EXCLUDED.access_token,
             refresh_token = EXCLUDED.refresh_token,
             token_expires_at = EXCLUDED.token_expires_at,
             last_activities = '{{}}'::jsonb,
             last_etags = '{{}}'::jsonb,
             binding_version = user_scrobble_accounts.binding_version + 1,
             last_error = NULL,
             updated_at = NOW()
         RETURNING {ACCOUNT_SELECT_COLS}"
    );
    let row = sqlx::query_as(sql)
        .bind(user_id)
        .bind(provider)
        .bind(remote_username)
        .bind(access_token)
        .bind(refresh_token)
        .bind(token_expires_at)
        .fetch_one(pool)
        .await?;
    Ok(row)
}

/// Atomically persists rotated tokens ONLY if `refresh_token` still matches
/// `expected_refresh_token`, preventing a stale refresh from overwriting a
/// concurrent rebind or resurrecting a disconnected account.
pub async fn update_tokens_if_refresh_matches(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_refresh_token: &str,
    new_access_token: &str,
    new_refresh_token: &str,
    new_expires_at: DateTime<Utc>,
) -> AppResult<Option<UserScrobbleAccountRow>> {
    let sql = trusted_sql!(
        "UPDATE user_scrobble_accounts
            SET access_token = $4,
                refresh_token = $5,
                token_expires_at = $6,
                last_error = NULL,
                updated_at = NOW()
          WHERE user_id = $1
            AND provider = $2
            AND refresh_token = $3
         RETURNING {ACCOUNT_SELECT_COLS}"
    );
    let row = sqlx::query_as(sql)
        .bind(user_id)
        .bind(provider)
        .bind(expected_refresh_token)
        .bind(new_access_token)
        .bind(new_refresh_token)
        .bind(new_expires_at)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// Updates user sync options. Resets incremental sync cursors whenever
/// `reset_cursors` is true (e.g., excluded libraries changed or import flags
/// newly enabled) so previously skipped remote records are reconsidered.
pub async fn update_options(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    options: &ScrobbleAccountOptionsUpdate,
    reset_cursors: bool,
) -> AppResult<Option<UserScrobbleAccountRow>> {
    let sync_collection = if provider == "ducklog" {
        false
    } else {
        options.sync_collection
    };
    let sql = trusted_sql!(
        "UPDATE user_scrobble_accounts
            SET enabled = $3,
                scrobble_enabled = $4,
                sync_manual_playstate = $5,
                sync_favorites = $6,
                sync_collection = $7,
                import_watched_enabled = $8,
                import_playback_progress = $9,
                skip_unwatched_import = $10,
                excluded_library_ids = $11,
                last_activities = CASE WHEN $12 THEN '{{}}'::jsonb ELSE last_activities END,
                last_etags = CASE WHEN $12 THEN '{{}}'::jsonb ELSE last_etags END,
                binding_version = CASE WHEN $12 THEN binding_version + 1 ELSE binding_version END,
                updated_at = NOW()
          WHERE user_id = $1 AND provider = $2
         RETURNING {ACCOUNT_SELECT_COLS}"
    );
    let row = sqlx::query_as(sql)
        .bind(user_id)
        .bind(provider)
        .bind(options.enabled)
        .bind(options.scrobble_enabled)
        .bind(options.sync_manual_playstate)
        .bind(options.sync_favorites)
        .bind(sync_collection)
        .bind(options.import_watched_enabled)
        .bind(options.import_playback_progress)
        .bind(options.skip_unwatched_import)
        .bind(&options.excluded_library_ids)
        .bind(reset_cursors)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_sync_state(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    last_activities: &JsonValue,
    last_etags: &JsonValue,
    last_sync_at: DateTime<Utc>,
    last_error: Option<&str>,
) -> AppResult<bool> {
    let result = sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET last_activities = $4,
                  last_etags = $5,
                  last_sync_at = $6,
                  last_error = $7,
                  updated_at = NOW()
            WHERE user_id = $1
              AND provider = $2
              AND binding_version = $3"#,
    )
    .bind(user_id)
    .bind(provider)
    .bind(expected_binding_version)
    .bind(last_activities)
    .bind(last_etags)
    .bind(last_sync_at)
    .bind(last_error)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn record_error(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    error: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET last_error = $3,
                  updated_at = NOW()
            WHERE user_id = $1 AND provider = $2"#,
    )
    .bind(user_id)
    .bind(provider)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

/// Disables an account after an unrecoverable OAuth `invalid_grant` error so
/// background delivery stops hammering refresh until the user re-authorizes.
pub async fn disable_with_error(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    error: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET enabled = FALSE,
                  last_error = $3,
                  updated_at = NOW()
            WHERE user_id = $1 AND provider = $2"#,
    )
    .bind(user_id)
    .bind(provider)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete(pool: &PgPool, user_id: Uuid, provider: &str) -> AppResult<bool> {
    let result =
        sqlx::query("DELETE FROM user_scrobble_accounts WHERE user_id = $1 AND provider = $2")
            .bind(user_id)
            .bind(provider)
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// Batch-resolves media targets for real-time scrobble / manual playstate /
/// favorite events from `media_versions.id`. Joins parent `Series` via
/// `ep_ent.series_id -> series_ver.id -> series_ent.id`.
pub async fn resolve_media_targets(
    pool: &PgPool,
    version_ids: &[i64],
) -> AppResult<Vec<ScrobbleMediaTarget>> {
    if version_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as(
        r#"SELECT v.id AS version_id,
                  e.type AS entity_type,
                  e.library_id,
                  e.user_data_key AS data_key,
                  e.name,
                  e.production_year,
                  e.provider_ids,
                  e.parent_index_number AS season_number,
                  e.index_number AS episode_number,
                  se.name AS series_name,
                  se.production_year AS series_year,
                  se.provider_ids AS series_provider_ids,
                  v.run_time_ticks
             FROM media_versions v
             JOIN media_entities e ON e.id = v.entity_id
             LEFT JOIN media_versions sv ON sv.id = e.series_id
             LEFT JOIN media_entities se ON se.id = sv.entity_id
            WHERE v.id = ANY($1)"#,
    )
    .bind(version_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Lists deduplicated local movies accessible to `user_id` under their
/// `UserAccessContext` (visible libraries minus excluded libraries, parental
/// rating limit, and tag policy). Deduplicates by `user_data_key` AFTER
/// applying library/policy filters so cross-library copies and multi-version
/// files collapse to one canonical sync candidate.
#[allow(clippy::too_many_arguments)]
pub async fn list_syncable_movies(
    pool: &PgPool,
    user_id: Uuid,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<SyncableMovieRow>> {
    if effective_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_sql = policy_filter_sql(
        "e",
        "$3",
        "$4",
        "$5",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = trusted_sql!(
        "SELECT DISTINCT ON (e.user_data_key)
                v.id AS version_id,
                e.library_id,
                e.user_data_key AS data_key,
                e.name,
                e.production_year,
                e.provider_ids,
                v.run_time_ticks,
                COALESCE(u.played, FALSE) AS played,
                COALESCE(u.play_count, 0) AS play_count,
                u.last_played_date,
                COALESCE(u.playback_position_ticks, 0) AS playback_position_ticks,
                u.playback_position_updated_at
           FROM media_entities e
           JOIN media_versions v ON v.id = e.primary_version_id
           LEFT JOIN user_item_data u
             ON u.user_id = $1 AND u.data_key = e.user_data_key
          WHERE e.type = 'Movie'
            AND e.primary_version_id IS NOT NULL
            AND e.library_id = ANY($2)
            AND {policy_sql}
          ORDER BY e.user_data_key, e.date_created ASC, e.id ASC"
    );
    let rows = sqlx::query_as(sql)
        .bind(user_id)
        .bind(effective_library_ids)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Lists deduplicated local episodes accessible to `user_id` under their
/// `UserAccessContext`. Joins parent Series via `e.series_id -> sv.id -> se.id`.
#[allow(clippy::too_many_arguments)]
pub async fn list_syncable_episodes(
    pool: &PgPool,
    user_id: Uuid,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<SyncableEpisodeRow>> {
    if effective_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_sql = policy_filter_sql(
        "e",
        "$3",
        "$4",
        "$5",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = trusted_sql!(
        "SELECT DISTINCT ON (e.user_data_key)
                v.id AS version_id,
                e.library_id,
                e.user_data_key AS data_key,
                e.name,
                e.parent_index_number AS season_number,
                e.index_number AS episode_number,
                se.name AS series_name,
                se.production_year AS series_year,
                se.provider_ids AS series_provider_ids,
                e.provider_ids AS episode_provider_ids,
                v.run_time_ticks,
                COALESCE(u.played, FALSE) AS played,
                COALESCE(u.play_count, 0) AS play_count,
                u.last_played_date,
                COALESCE(u.playback_position_ticks, 0) AS playback_position_ticks,
                u.playback_position_updated_at
           FROM media_entities e
           JOIN media_versions v ON v.id = e.primary_version_id
           LEFT JOIN media_versions sv ON sv.id = e.series_id
           LEFT JOIN media_entities se ON se.id = sv.entity_id
           LEFT JOIN user_item_data u
             ON u.user_id = $1 AND u.data_key = e.user_data_key
          WHERE e.type = 'Episode'
            AND e.primary_version_id IS NOT NULL
            AND e.library_id = ANY($2)
            AND {policy_sql}
          ORDER BY e.user_data_key, e.date_created ASC, e.id ASC"
    );
    let rows = sqlx::query_as(sql)
        .bind(user_id)
        .bind(effective_library_ids)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Lists deduplicated local series accessible to `user_id` (used for Trakt Collection export).
pub async fn list_syncable_series(
    pool: &PgPool,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<SyncableSeriesRow>> {
    if effective_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = normalize_policy_tags(policy_tags);
    let policy_sql = policy_filter_sql(
        "e",
        "$2",
        "$3",
        "$4",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let sql = trusted_sql!(
        "SELECT DISTINCT ON (e.user_data_key)
                v.id AS version_id,
                e.library_id,
                e.user_data_key AS data_key,
                e.name,
                e.production_year,
                e.provider_ids
           FROM media_entities e
           JOIN media_versions v ON v.id = e.primary_version_id
          WHERE e.type = 'Series'
            AND e.primary_version_id IS NOT NULL
            AND e.library_id = ANY($1)
            AND {policy_sql}
          ORDER BY e.user_data_key, e.date_created ASC, e.id ASC"
    );
    let rows = sqlx::query_as(sql)
        .bind(effective_library_ids)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Applies remote watched states while preserving per-item `last_watched_at`
/// timestamps and protecting newer local rewatch resume positions.
/// Strictly obeys `resolve_version_data_keys_locked` (Tier 2a -> Tier 2c) and
/// ascending `data_key` lock ordering (Tier 3).
pub async fn apply_remote_watched_batch(
    pool: &PgPool,
    user_id: Uuid,
    updates: &[RemoteWatchedUpdate],
) -> AppResult<usize> {
    if updates.is_empty() {
        return Ok(0);
    }
    let version_ids: Vec<i64> = updates.iter().map(|u| u.version_id).collect();
    let mut tx = pool.begin().await?;
    let key_map = resolve_version_data_keys_locked(&mut tx, &version_ids).await?;

    // Collapse by ascending `data_key` (keep newest watched_at & max plays).
    let mut by_key: BTreeMap<String, (DateTime<Utc>, i32)> = BTreeMap::new();
    for update in updates {
        let Some(data_key) = key_map.get(&update.version_id) else {
            continue;
        };
        let plays = update.plays.max(1);
        by_key
            .entry(data_key.clone())
            .and_modify(|(existing_at, existing_plays)| {
                if update.watched_at > *existing_at {
                    *existing_at = update.watched_at;
                }
                *existing_plays = (*existing_plays).max(plays);
            })
            .or_insert((update.watched_at, plays));
    }
    if by_key.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }

    let mut keys = Vec::with_capacity(by_key.len());
    let mut watched_ats = Vec::with_capacity(by_key.len());
    let mut plays_list = Vec::with_capacity(by_key.len());
    for (key, (watched_at, plays)) in by_key {
        keys.push(key);
        watched_ats.push(watched_at);
        plays_list.push(plays);
    }

    // Protect a newer local manual "Mark Unplayed" reset (`played=FALSE`,
    // `ticks=0`, `last_played_date IS NULL`, `playback_position_updated_at`
    // strictly newer than the incoming remote watch) so older remote history
    // never resurrects an explicitly cleared item.
    const MANUAL_UNPLAYED_IS_NEWER: &str = "(
        user_item_data.played = FALSE
        AND user_item_data.playback_position_ticks = 0
        AND user_item_data.last_played_date IS NULL
        AND user_item_data.playback_position_updated_at IS NOT NULL
        AND user_item_data.playback_position_updated_at > EXCLUDED.last_played_date
    )";

    let result = sqlx::query(trusted_sql!(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at, hide_from_resume
           )
           SELECT $1, d.data_key, 0, TRUE, d.plays, d.watched_at, d.watched_at, FALSE
           FROM UNNEST($2::text[], $3::timestamptz[], $4::int4[])
                AS d(data_key, watched_at, plays)
           ORDER BY d.data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               played = CASE
                   WHEN user_item_data.playback_position_ticks > 0
                    AND user_item_data.playback_position_updated_at IS NOT NULL
                    AND user_item_data.playback_position_updated_at > EXCLUDED.last_played_date
                   THEN user_item_data.played
                   ELSE TRUE
               END,
               play_count = GREATEST(user_item_data.play_count, EXCLUDED.play_count),
               last_played_date = CASE
                   WHEN user_item_data.last_played_date IS NULL THEN EXCLUDED.last_played_date
                   ELSE GREATEST(user_item_data.last_played_date, EXCLUDED.last_played_date)
               END,
               playback_position_ticks = CASE
                   WHEN user_item_data.playback_position_updated_at IS NULL
                     OR EXCLUDED.last_played_date >= user_item_data.playback_position_updated_at
                   THEN 0
                   ELSE user_item_data.playback_position_ticks
               END,
               playback_position_updated_at = CASE
                   WHEN user_item_data.playback_position_updated_at IS NULL
                     OR EXCLUDED.last_played_date >= user_item_data.playback_position_updated_at
                   THEN EXCLUDED.last_played_date
                   ELSE user_item_data.playback_position_updated_at
               END
           WHERE NOT {MANUAL_UNPLAYED_IS_NEWER}
             AND (
               (
                   user_item_data.played = FALSE
                   AND NOT (
                       user_item_data.playback_position_ticks > 0
                       AND user_item_data.playback_position_updated_at IS NOT NULL
                       AND user_item_data.playback_position_updated_at > EXCLUDED.last_played_date
                   )
               )
               OR user_item_data.last_played_date IS NULL
               OR EXCLUDED.last_played_date > user_item_data.last_played_date
               OR user_item_data.play_count < EXCLUDED.play_count
             )"#
    ))
    .bind(user_id)
    .bind(&keys)
    .bind(&watched_ats)
    .bind(&plays_list)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(result.rows_affected() as usize)
}

/// Reverses `played` to `FALSE` only for rows that are currently `played = TRUE`,
/// without destroying resume positions or play timestamps of active rewatches.
pub async fn apply_remote_unwatched_batch(
    pool: &PgPool,
    user_id: Uuid,
    version_ids: &[i64],
) -> AppResult<usize> {
    if version_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    let key_map = resolve_version_data_keys_locked(&mut tx, version_ids).await?;
    let mut keys: Vec<String> = key_map.into_values().collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }

    // Lock rows in ascending `data_key` order (Tier 3 lock hierarchy) and only
    // flip `played = FALSE` while preserving historical `play_count`.
    let result = sqlx::query(
        r#"WITH locked AS (
               SELECT user_id, data_key
                 FROM user_item_data
                WHERE user_id = $1
                  AND data_key = ANY($2)
                  AND played = TRUE
                ORDER BY data_key COLLATE "C" ASC
                  FOR UPDATE
           )
           UPDATE user_item_data u
              SET played = FALSE
             FROM locked
            WHERE u.user_id = locked.user_id
              AND u.data_key = locked.data_key"#,
    )
    .bind(user_id)
    .bind(&keys)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(result.rows_affected() as usize)
}

/// Applies remote paused playback positions ONLY when the local item is not
/// marked played and `paused_at` is strictly newer than the local
/// `playback_position_updated_at`. Sets `last_played_date` and
/// `hide_from_resume = FALSE` so imported progress is immediately visible in
/// Emby's Continue Watching (`/Items/Resume`) query.
pub async fn apply_remote_resume_batch(
    pool: &PgPool,
    user_id: Uuid,
    updates: &[RemoteResumeUpdate],
) -> AppResult<usize> {
    if updates.is_empty() {
        return Ok(0);
    }
    let version_ids: Vec<i64> = updates.iter().map(|u| u.version_id).collect();
    let mut tx = pool.begin().await?;
    let key_map = resolve_version_data_keys_locked(&mut tx, &version_ids).await?;

    let mut by_key: BTreeMap<String, (i64, DateTime<Utc>)> = BTreeMap::new();
    for update in updates {
        if update.position_ticks <= 0 {
            continue;
        }
        let Some(data_key) = key_map.get(&update.version_id) else {
            continue;
        };
        by_key
            .entry(data_key.clone())
            .and_modify(|(pos, paused_at)| {
                if update.paused_at > *paused_at {
                    *pos = update.position_ticks;
                    *paused_at = update.paused_at;
                }
            })
            .or_insert((update.position_ticks, update.paused_at));
    }
    if by_key.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }

    let mut keys = Vec::with_capacity(by_key.len());
    let mut positions = Vec::with_capacity(by_key.len());
    let mut paused_ats = Vec::with_capacity(by_key.len());
    for (key, (pos, paused_at)) in by_key {
        keys.push(key);
        positions.push(pos);
        paused_ats.push(paused_at);
    }

    let result = sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at, hide_from_resume
           )
           SELECT $1, d.data_key, d.position_ticks, FALSE, 0, d.paused_at, d.paused_at, FALSE
           FROM UNNEST($2::text[], $3::int8[], $4::timestamptz[])
                AS d(data_key, position_ticks, paused_at)
           ORDER BY d.data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               playback_position_ticks = EXCLUDED.playback_position_ticks,
               playback_position_updated_at = EXCLUDED.playback_position_updated_at,
               last_played_date = CASE
                   WHEN user_item_data.last_played_date IS NULL THEN EXCLUDED.last_played_date
                   ELSE GREATEST(user_item_data.last_played_date, EXCLUDED.last_played_date)
               END,
               hide_from_resume = FALSE
           WHERE user_item_data.played = FALSE
             AND (
                 user_item_data.playback_position_updated_at IS NULL
                 OR EXCLUDED.playback_position_updated_at > user_item_data.playback_position_updated_at
             )"#,
    )
    .bind(user_id)
    .bind(&keys)
    .bind(&positions)
    .bind(&paused_ats)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(result.rows_affected() as usize)
}
