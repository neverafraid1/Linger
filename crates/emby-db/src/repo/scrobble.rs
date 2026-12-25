//! PostgreSQL repository for Trakt & DuckLog per-user bindings and sync state.

use crate::models::UserScrobbleAccountRow;
use crate::repo::positional_policy_filter;
use crate::repo::user_data_key::resolve_version_data_keys_locked;
use chrono::{DateTime, Utc};
use emby_core::error::{AppError, AppResult};
use serde_json::Value as JsonValue;
use sqlx::{FromRow, PgPool, Postgres, Transaction};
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
    pub episode_end_number: Option<i32>,
    pub media_path: Option<String>,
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
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub media_streams: JsonValue,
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
    pub episode_end_number: Option<i32>,
    pub media_path: Option<String>,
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

/// A stale operation must stop, even when the replacement has the same tokens.
#[derive(Debug)]
pub enum BindingWriteError {
    StaleBinding,
    Database(AppError),
}

impl From<sqlx::Error> for BindingWriteError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.into())
    }
}

impl From<AppError> for BindingWriteError {
    fn from(err: AppError) -> Self {
        Self::Database(err)
    }
}

fn require_binding(affected: u64) -> Result<(), BindingWriteError> {
    match affected {
        0 => Err(BindingWriteError::StaleBinding),
        _ => Ok(()),
    }
}

#[derive(Debug, Clone)]
pub struct RemoteWatchedUpdate {
    pub version_id: i64,
    pub expected_user_data_key: String,
    pub watched_at: Option<DateTime<Utc>>,
    pub plays: i32,
}

#[derive(Debug, Clone)]
pub struct RemoteResumeUpdate {
    pub version_id: i64,
    pub expected_user_data_key: String,
    pub position_ticks: i64,
    pub paused_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RemoteUnwatchedUpdate {
    pub version_id: i64,
    pub expected_user_data_key: String,
    pub observed_updated_at: Option<DateTime<Utc>>,
    pub observed_last_played_at: Option<DateTime<Utc>>,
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
    // Inserts use the sequence default. Allocate again under the conflict
    // lock so a delayed upsert cannot install an earlier proposed version.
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
             binding_version = nextval('public.user_scrobble_accounts_binding_version_seq'),
             last_sync_at = NULL,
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
/// concurrent rebind or resurrecting a disconnected account. A reused token
/// is insufficient without the same enabled binding version.
#[allow(clippy::too_many_arguments)]
pub async fn update_tokens_if_refresh_matches(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    expected_refresh_token: &str,
    new_access_token: &str,
    new_refresh_token: &str,
    new_expires_at: DateTime<Utc>,
) -> Result<UserScrobbleAccountRow, BindingWriteError> {
    let sql = trusted_sql!(
        "UPDATE user_scrobble_accounts
            SET access_token = $4,
                refresh_token = $5,
                token_expires_at = $6,
                last_error = NULL,
                updated_at = NOW()
          WHERE user_id = $1
            AND provider = $2
            AND refresh_token = $3 AND binding_version = $7 AND enabled
         RETURNING {ACCOUNT_SELECT_COLS}"
    );
    let row = sqlx::query_as(sql)
        .bind(user_id)
        .bind(provider)
        .bind(expected_refresh_token)
        .bind(new_access_token)
        .bind(new_refresh_token)
        .bind(new_expires_at)
        .bind(expected_binding_version)
        .fetch_optional(pool)
        .await?;
    row.ok_or(BindingWriteError::StaleBinding)
}

/// Updates user sync options. Resets incremental sync cursors whenever
/// `reset_cursors` is true (e.g., excluded libraries changed or import flags
/// newly enabled) so previously skipped remote records are reconsidered.
pub async fn update_options(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    options: &ScrobbleAccountOptionsUpdate,
    reset_cursors: bool,
) -> Result<UserScrobbleAccountRow, BindingWriteError> {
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
                binding_version = CASE
                    WHEN $12 OR (enabled, scrobble_enabled, sync_manual_playstate, sync_favorites,
                                 sync_collection, import_watched_enabled, import_playback_progress,
                                 skip_unwatched_import, excluded_library_ids)
                         IS DISTINCT FROM ($3, $4, $5, $6, $7, $8, $9, $10, $11)
                    THEN nextval('public.user_scrobble_accounts_binding_version_seq')
                    ELSE binding_version
                END,
                updated_at = NOW()
          WHERE user_id = $1 AND provider = $2 AND binding_version = $13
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
        .bind(expected_binding_version)
        .fetch_optional(pool)
        .await?;
    row.ok_or(BindingWriteError::StaleBinding)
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
) -> Result<(), BindingWriteError> {
    let result = sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET last_activities = $4,
                  last_etags = $5,
                  last_sync_at = CASE WHEN $7::text IS NULL THEN $6 ELSE last_sync_at END,
                  last_error = $7,
                  updated_at = NOW()
            WHERE user_id = $1
              AND provider = $2
              AND binding_version = $3 AND enabled"#,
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
    require_binding(result.rows_affected())
}

pub async fn record_error(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    error: Option<&str>,
) -> Result<(), BindingWriteError> {
    let result = sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET last_error = $4,
                  updated_at = NOW()
            WHERE user_id = $1 AND provider = $2 AND binding_version = $3 AND enabled"#,
    )
    .bind(user_id)
    .bind(provider)
    .bind(expected_binding_version)
    .bind(error)
    .execute(pool)
    .await?;
    require_binding(result.rows_affected())
}

/// Disables an account after an unrecoverable OAuth `invalid_grant` error so
/// background delivery stops hammering refresh until the user re-authorizes.
pub async fn disable_with_error(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    expected_refresh_token: &str,
    error: &str,
) -> Result<(), BindingWriteError> {
    let result = sqlx::query(
        r#"UPDATE user_scrobble_accounts
              SET enabled = FALSE,
                  binding_version = nextval('public.user_scrobble_accounts_binding_version_seq'),
                  last_error = $4,
                  updated_at = NOW()
            WHERE user_id = $1 AND provider = $2 AND binding_version = $3 AND enabled
              AND refresh_token = $5"#,
    )
    .bind(user_id)
    .bind(provider)
    .bind(expected_binding_version)
    .bind(error)
    .bind(expected_refresh_token)
    .execute(pool)
    .await?;
    require_binding(result.rows_affected())
}

/// Revoke exactly the token of the row removed by this disconnect.
pub async fn delete_returning_token(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
) -> AppResult<Option<String>> {
    let token = sqlx::query_scalar(
        "DELETE FROM user_scrobble_accounts
          WHERE user_id = $1 AND provider = $2 RETURNING access_token",
    )
    .bind(user_id)
    .bind(provider)
    .fetch_optional(pool)
    .await?;
    Ok(token)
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
                  CASE
                      WHEN length(e.extra_data->>'IndexNumberEnd') BETWEEN 1 AND 6
                       AND (e.extra_data->>'IndexNumberEnd') ~ '^[0-9]+$'
                      THEN (e.extra_data->>'IndexNumberEnd')::int4
                      ELSE NULL
                  END AS episode_end_number,
                  v.path AS media_path,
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
    list_syncable_videos(
        pool,
        user_id,
        effective_library_ids,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
        SyncableVideo::Movie,
    )
    .await
}

/// Lists deduplicated local movies matching any entity owning `version_ids`
/// (even if a non-primary sibling version ID was supplied).
#[allow(clippy::too_many_arguments)]
pub async fn list_syncable_movies_by_versions(
    pool: &PgPool,
    user_id: Uuid,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    version_ids: &[i64],
) -> AppResult<Vec<SyncableMovieRow>> {
    list_syncable_videos(
        pool,
        user_id,
        effective_library_ids,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        Some(version_ids),
        SyncableVideo::Movie,
    )
    .await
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
    list_syncable_videos(
        pool,
        user_id,
        effective_library_ids,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        None,
        SyncableVideo::Episode,
    )
    .await
}

/// Lists deduplicated local episodes matching any entity owning `version_ids`
/// (even if a non-primary sibling version ID was supplied).
#[allow(clippy::too_many_arguments)]
pub async fn list_syncable_episodes_by_versions(
    pool: &PgPool,
    user_id: Uuid,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    version_ids: &[i64],
) -> AppResult<Vec<SyncableEpisodeRow>> {
    list_syncable_videos(
        pool,
        user_id,
        effective_library_ids,
        parental_rating_limit,
        policy_tags,
        policy_inclusive,
        Some(version_ids),
        SyncableVideo::Episode,
    )
    .await
}

enum SyncableVideo {
    Movie,
    Episode,
}

#[allow(clippy::too_many_arguments)]
async fn list_syncable_videos<T>(
    pool: &PgPool,
    user_id: Uuid,
    effective_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    version_ids: Option<&[i64]>,
    kind: SyncableVideo,
) -> AppResult<Vec<T>>
where
    T: for<'r> FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    if effective_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    if version_ids.is_some_and(<[i64]>::is_empty) {
        return Ok(Vec::new());
    }
    let (normalized_tags, policy_sql) =
        positional_policy_filter("e", 3, policy_tags, policy_inclusive);
    let (item_type, fields, series_joins) = match kind {
        SyncableVideo::Movie => (
            "Movie",
            "e.production_year, e.provider_ids, v.width, v.height, v.media_streams",
            "",
        ),
        SyncableVideo::Episode => (
            "Episode",
            "e.parent_index_number AS season_number,
             e.index_number AS episode_number,
             CASE
                 WHEN length(e.extra_data->>'IndexNumberEnd') BETWEEN 1 AND 6
                  AND (e.extra_data->>'IndexNumberEnd') ~ '^[0-9]+$'
                 THEN (e.extra_data->>'IndexNumberEnd')::int4
                 ELSE NULL
             END AS episode_end_number,
             v.path AS media_path,
             se.name AS series_name,
             se.production_year AS series_year,
             se.provider_ids AS series_provider_ids,
             e.provider_ids AS episode_provider_ids",
            "LEFT JOIN media_versions sv ON sv.id = e.series_id
             LEFT JOIN media_entities se ON se.id = sv.entity_id",
        ),
    };
    let version_filter = if version_ids.is_some() {
        "AND e.id IN (SELECT entity_id FROM media_versions WHERE id = ANY($6))"
    } else {
        ""
    };
    let sql = trusted_sql!(
        "SELECT DISTINCT ON (e.user_data_key)
                v.id AS version_id,
                e.library_id,
                e.user_data_key AS data_key,
                e.name,
                {fields},
                v.run_time_ticks,
                COALESCE(u.played, FALSE) AS played,
                COALESCE(u.play_count, 0) AS play_count,
                u.last_played_date,
                COALESCE(u.playback_position_ticks, 0) AS playback_position_ticks,
                u.playback_position_updated_at
           FROM media_entities e
           JOIN media_versions v ON v.id = e.primary_version_id
           {series_joins}
           LEFT JOIN user_item_data u
             ON u.user_id = $1 AND u.data_key = e.user_data_key
          WHERE e.type = '{item_type}'
            AND e.primary_version_id IS NOT NULL
            AND e.library_id = ANY($2)
            AND {policy_sql}
            {version_filter}
          ORDER BY e.user_data_key, e.date_created ASC, e.id ASC"
    );
    let mut query = sqlx::query_as(sql)
        .bind(user_id)
        .bind(effective_library_ids)
        .bind(parental_rating_limit)
        .bind(normalized_tags)
        .bind(policy_inclusive);
    if let Some(vids) = version_ids {
        query = query.bind(vids);
    }
    let rows = query.fetch_all(pool).await?;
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
    let (normalized_tags, policy_sql) =
        positional_policy_filter("e", 2, policy_tags, policy_inclusive);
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

/// Lock the user before the binding, then versions and entities. User deletion
/// locks the parent before cascading to the binding, so waiting for the
/// user_item_data foreign key check to lock the parent can deadlock.
async fn lock_matching_updates<'a, T>(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    updates: &'a [T],
    identity: impl Fn(&T) -> (i64, &str),
) -> Result<Vec<&'a T>, BindingWriteError> {
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(BindingWriteError::StaleBinding)?;

    sqlx::query(
        "SELECT 1 FROM user_scrobble_accounts
          WHERE user_id = $1 AND provider = $2 AND binding_version = $3 AND enabled = TRUE
          FOR SHARE",
    )
    .bind(user_id)
    .bind(provider)
    .bind(expected_binding_version)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(BindingWriteError::StaleBinding)?;

    let version_ids: Vec<_> = updates.iter().map(|u| identity(u).0).collect();
    let keys = resolve_version_data_keys_locked(tx, &version_ids).await?;
    Ok(updates
        .iter()
        .filter(|u| {
            let (version_id, expected) = identity(u);
            keys.get(&version_id).map(String::as_str) == Some(expected)
        })
        .collect())
}

/// Dated watches can contribute historical play counts during a rewatch.
/// Undated watches may only fill an empty playback state.
pub async fn apply_remote_watched_batch(
    pool: &PgPool,
    user_id: Uuid,
    provider: &str,
    expected_binding_version: i64,
    updates: &[RemoteWatchedUpdate],
) -> Result<usize, BindingWriteError> {
    if updates.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    let updates = lock_matching_updates(
        &mut tx,
        user_id,
        provider,
        expected_binding_version,
        updates,
        |u| (u.version_id, u.expected_user_data_key.as_str()),
    )
    .await?;

    // Collapse by ascending `data_key` (keep newest watched_at & max plays).
    let mut by_key: BTreeMap<String, (Option<DateTime<Utc>>, i32)> = BTreeMap::new();
    for update in updates {
        let plays = update.plays.max(1);
        by_key
            .entry(update.expected_user_data_key.clone())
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

    // A direct zero-count edit may retain a last_played_date. Both local
    // timestamps are lower bounds for a watch that could supersede a reset.
    let result = sqlx::query(
        r#"INSERT INTO user_item_data AS u (
                user_id, data_key, playback_position_ticks, played, play_count,
                last_played_date, playback_position_updated_at, hide_from_resume
           )
           SELECT $1, d.data_key, 0, TRUE, d.plays, d.watched_at, d.watched_at, FALSE
           FROM UNNEST($2::text[], $3::timestamptz[], $4::int4[])
                AS d(data_key, watched_at, plays)
           ORDER BY d.data_key COLLATE "C"
           ON CONFLICT (user_id, data_key) DO UPDATE SET
               played = CASE
                   WHEN u.playback_position_ticks > 0
                    AND GREATEST(u.playback_position_updated_at, u.last_played_date)
                        > EXCLUDED.last_played_date
                   THEN u.played
                   ELSE TRUE
               END,
               play_count = GREATEST(u.play_count, EXCLUDED.play_count),
               last_played_date = GREATEST(u.last_played_date, EXCLUDED.last_played_date),
               playback_position_ticks = CASE
                   WHEN GREATEST(u.playback_position_updated_at, u.last_played_date)
                        > EXCLUDED.last_played_date
                   THEN u.playback_position_ticks
                   ELSE 0
               END,
               playback_position_updated_at =
                   GREATEST(u.playback_position_updated_at, EXCLUDED.last_played_date)
           WHERE CASE
               WHEN EXCLUDED.last_played_date IS NULL THEN
                   NOT u.played AND u.playback_position_ticks = 0 AND u.play_count = 0
                   AND u.playback_position_updated_at IS NULL AND u.last_played_date IS NULL
               WHEN NOT u.played AND u.playback_position_ticks = 0
                    AND (u.play_count = 0 OR u.last_played_date IS NULL) THEN
                   (u.playback_position_updated_at IS NULL
                    OR EXCLUDED.last_played_date > u.playback_position_updated_at)
                   AND (u.last_played_date IS NULL
                    OR EXCLUDED.last_played_date > u.last_played_date)
               ELSE
                   (NOT u.played AND (u.playback_position_ticks = 0
                       OR EXCLUDED.last_played_date >=
                          GREATEST(u.playback_position_updated_at, u.last_played_date)))
                   OR u.last_played_date IS NULL
                   OR EXCLUDED.last_played_date > u.last_played_date
                   OR u.play_count < EXCLUDED.play_count
           END"#,
    )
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
    provider: &str,
    expected_binding_version: i64,
    updates: &[RemoteUnwatchedUpdate],
) -> Result<usize, BindingWriteError> {
    if updates.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    let updates = lock_matching_updates(
        &mut tx,
        user_id,
        provider,
        expected_binding_version,
        updates,
        |u| (u.version_id, u.expected_user_data_key.as_str()),
    )
    .await?;

    let mut keys = Vec::with_capacity(updates.len());
    let mut updated_ats = Vec::with_capacity(updates.len());
    let mut last_played_ats = Vec::with_capacity(updates.len());
    for update in updates {
        keys.push(update.expected_user_data_key.as_str());
        updated_ats.push(update.observed_updated_at);
        last_played_ats.push(update.observed_last_played_at);
    }

    // Lock in canonical key order, then compare against the pre-fetch snapshot.
    // A local rewatch can advance either timestamp independently.
    let result = sqlx::query(
        r#"WITH locked AS (
               SELECT u.user_id, u.data_key, d.observed_updated_at, d.observed_last_played_at
                 FROM user_item_data u
                 JOIN UNNEST($2::text[], $3::timestamptz[], $4::timestamptz[])
                    AS d(data_key, observed_updated_at, observed_last_played_at)
                   ON d.data_key = u.data_key
                WHERE u.user_id = $1 AND u.played
                ORDER BY u.data_key COLLATE "C"
                  FOR UPDATE OF u
           )
           UPDATE user_item_data u
              SET played = FALSE
             FROM locked
            WHERE u.user_id = locked.user_id AND u.data_key = locked.data_key AND u.played
              AND u.playback_position_updated_at IS NOT DISTINCT FROM locked.observed_updated_at
              AND u.last_played_date IS NOT DISTINCT FROM locked.observed_last_played_at"#,
    )
    .bind(user_id)
    .bind(&keys)
    .bind(&updated_ats)
    .bind(&last_played_ats)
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
    provider: &str,
    expected_binding_version: i64,
    updates: &[RemoteResumeUpdate],
) -> Result<usize, BindingWriteError> {
    if updates.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    let updates = lock_matching_updates(
        &mut tx,
        user_id,
        provider,
        expected_binding_version,
        updates,
        |u| (u.version_id, u.expected_user_data_key.as_str()),
    )
    .await?;

    let mut by_key: BTreeMap<String, (i64, DateTime<Utc>)> = BTreeMap::new();
    for update in updates {
        if update.position_ticks <= 0 {
            continue;
        }
        by_key
            .entry(update.expected_user_data_key.clone())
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
