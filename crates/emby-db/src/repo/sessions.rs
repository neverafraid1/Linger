//! Repository for sessions table.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::SessionRow;

const SELECT_COLS: &str = r#"
    id, user_id, device_id, device_name, client_name, client_version,
    app_version, remote_end_point, last_activity_date,
    now_playing_item_id, now_playing_position_ticks,
    is_active, capabilities, created_at
"#;

pub async fn get_by_token(pool: &PgPool, token: &str) -> AppResult<Option<SessionRow>> {
    let row = sqlx::query_as::<_, SessionRow>(
        r#"SELECT s.id, s.user_id, s.device_id, s.device_name, s.client_name,
                  s.client_version, s.app_version, s.remote_end_point, s.last_activity_date,
                  s.now_playing_item_id, s.now_playing_position_ticks,
                  s.is_active, s.capabilities, s.created_at
           FROM sessions s
           INNER JOIN session_access_tokens t ON t.session_id = s.id
           WHERE t.token = $1"#,
    )
    .bind(token)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_id(pool: &PgPool, id: &str) -> AppResult<Option<SessionRow>> {
    let row = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_active(pool: &PgPool) -> AppResult<Vec<SessionRow>> {
    let rows = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions WHERE is_active = TRUE ORDER BY last_activity_date DESC"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Read one active session by its canonical ID instead of materializing the
/// complete active-session list for `/Sessions?Id=...` requests.
pub async fn get_active_by_id(pool: &PgPool, id: &str) -> AppResult<Option<SessionRow>> {
    let row = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions WHERE id = $1 AND is_active = TRUE"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Device-scoped session polling is common in client management screens.
/// Keep the response ordering identical to the unfiltered active-session
/// query while allowing PostgreSQL to use the device lookup index first.
pub async fn get_active_by_device(pool: &PgPool, device_id: &str) -> AppResult<Vec<SessionRow>> {
    let rows = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions \
         WHERE device_id = $1 AND is_active = TRUE ORDER BY last_activity_date DESC"
    ))
    .bind(device_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_latest_active_by_device(
    pool: &PgPool,
    device_id: &str,
) -> AppResult<Option<SessionRow>> {
    let row = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions \
         WHERE device_id = $1 AND is_active = TRUE ORDER BY last_activity_date DESC LIMIT 1"
    ))
    .bind(device_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_active_by_user_and_device(
    pool: &PgPool,
    user_id: Uuid,
    device_id: &str,
) -> AppResult<Option<SessionRow>> {
    let row = sqlx::query_as::<_, SessionRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM sessions WHERE user_id = $1 AND device_id = $2 AND is_active = TRUE ORDER BY last_activity_date DESC LIMIT 1"
    ))
    .bind(user_id)
    .bind(device_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
async fn upsert_session_row<'e, E>(
    executor: E,
    session_id: &str,
    user_id: Option<Uuid>,
    device_id: &str,
    device_name: Option<&str>,
    client_name: Option<&str>,
    client_version: Option<&str>,
    app_version: Option<&str>,
    remote_end_point: Option<&str>,
    capabilities: &JsonValue,
) -> AppResult<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query(
        r#"INSERT INTO sessions (id, user_id, device_id, device_name, client_name,
               client_version, app_version, remote_end_point, capabilities)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
           ON CONFLICT (id) DO UPDATE SET
               user_id = COALESCE(EXCLUDED.user_id, sessions.user_id),
               device_id = EXCLUDED.device_id,
               device_name = COALESCE(EXCLUDED.device_name, sessions.device_name),
               client_name = COALESCE(EXCLUDED.client_name, sessions.client_name),
               client_version = COALESCE(EXCLUDED.client_version, sessions.client_version),
               app_version = COALESCE(EXCLUDED.app_version, sessions.app_version),
               remote_end_point = COALESCE(EXCLUDED.remote_end_point, sessions.remote_end_point),
               last_activity_date = NOW(),
               is_active = TRUE"#,
    )
    .bind(session_id)
    .bind(user_id)
    .bind(device_id)
    .bind(device_name)
    .bind(client_name)
    .bind(client_version)
    .bind(app_version)
    .bind(remote_end_point)
    .bind(capabilities)
    .execute(executor)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert(
    pool: &PgPool,
    session_id: &str,
    user_id: Option<Uuid>,
    device_id: &str,
    device_name: Option<&str>,
    client_name: Option<&str>,
    client_version: Option<&str>,
    app_version: Option<&str>,
    remote_end_point: Option<&str>,
    capabilities: &JsonValue,
) -> AppResult<()> {
    upsert_session_row(
        pool,
        session_id,
        user_id,
        device_id,
        device_name,
        client_name,
        client_version,
        app_version,
        remote_end_point,
        capabilities,
    )
    .await
}

/// Atomically upsert a session row and issue its access token in one transaction.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_with_access_token(
    pool: &PgPool,
    session_id: &str,
    user_id: Option<Uuid>,
    device_id: &str,
    device_name: Option<&str>,
    client_name: Option<&str>,
    client_version: Option<&str>,
    app_version: Option<&str>,
    remote_end_point: Option<&str>,
    capabilities: &JsonValue,
    token: &str,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    upsert_session_row(
        &mut *tx,
        session_id,
        user_id,
        device_id,
        device_name,
        client_name,
        client_version,
        app_version,
        remote_end_point,
        capabilities,
    )
    .await?;
    sqlx::query(
        "INSERT INTO session_access_tokens (token, session_id) VALUES ($1, $2) ON CONFLICT (token) DO UPDATE SET session_id = EXCLUDED.session_id",
    )
    .bind(token)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn access_token_for_session(
    pool: &PgPool,
    session_id: &str,
) -> AppResult<Option<String>> {
    let token = sqlx::query_scalar(
        "SELECT token FROM session_access_tokens WHERE session_id = $1 ORDER BY created_at ASC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(token)
}

pub async fn update_now_playing(
    pool: &PgPool,
    session_id: &str,
    item_id: Option<i64>,
    position_ticks: Option<i64>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE sessions SET
               now_playing_item_id = $2,
               now_playing_position_ticks = $3,
               last_activity_date = NOW()
           WHERE id = $1"#,
    )
    .bind(session_id)
    .bind(item_id)
    .bind(position_ticks)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clears `now_playing_item_id` / `now_playing_position_ticks` only if the
/// session is currently playing `expected_item_id` (or if `expected_item_id`
/// is `None` for anonymous stops). Returns `true` if the session row matched.
pub async fn clear_now_playing_if_matches(
    pool: &PgPool,
    session_id: &str,
    expected_item_id: Option<i64>,
) -> AppResult<bool> {
    let result = match expected_item_id {
        Some(expected) => {
            sqlx::query(
                r#"UPDATE sessions SET
                       now_playing_item_id = NULL,
                       now_playing_position_ticks = NULL,
                       last_activity_date = NOW()
                   WHERE id = $1
                     AND (now_playing_item_id IS NULL OR now_playing_item_id = $2)"#,
            )
            .bind(session_id)
            .bind(expected)
            .execute(pool)
            .await?
        }
        None => {
            sqlx::query(
                r#"UPDATE sessions SET
                       now_playing_item_id = NULL,
                       now_playing_position_ticks = NULL,
                       last_activity_date = NOW()
                   WHERE id = $1"#,
            )
            .bind(session_id)
            .execute(pool)
            .await?
        }
    };
    Ok(result.rows_affected() > 0)
}

/// Applies the newest reported position for each active playback session.
///
/// The current item predicate prevents a delayed progress report from
/// resurrecting playback after the client stopped or switched to another item.
pub async fn update_now_playing_positions_batch(
    pool: &PgPool,
    updates: &[(String, i64, i64)],
) -> AppResult<u64> {
    if updates.is_empty() {
        return Ok(0);
    }

    let session_ids: Vec<String> = updates
        .iter()
        .map(|(session_id, _, _)| session_id.clone())
        .collect();
    let item_ids: Vec<i64> = updates.iter().map(|(_, item_id, _)| *item_id).collect();
    let positions: Vec<i64> = updates
        .iter()
        .map(|(_, _, position_ticks)| *position_ticks)
        .collect();

    let result = sqlx::query(
        r#"WITH updates AS (
                SELECT *
                FROM UNNEST($1::text[], $2::bigint[], $3::bigint[])
                    AS incoming(session_id, item_id, position_ticks)
            )
            UPDATE sessions AS session
            SET now_playing_position_ticks = updates.position_ticks
            FROM updates
            WHERE session.id = updates.session_id
              AND session.now_playing_item_id = updates.item_id"#,
    )
    .bind(session_ids)
    .bind(item_ids)
    .bind(positions)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn clear_stale_now_playing(pool: &PgPool, older_than: DateTime<Utc>) -> AppResult<u64> {
    let result = sqlx::query(
        r#"UPDATE sessions SET
               now_playing_item_id = NULL,
               now_playing_position_ticks = NULL
           WHERE now_playing_item_id IS NOT NULL AND last_activity_date < $1"#,
    )
    .bind(older_than)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Atomically revoke an access token and mark its backing session inactive
/// in a single CTE statement so logout cannot leave a live token on an
/// inactive session.
pub async fn logout_by_access_token(pool: &PgPool, token: &str) -> AppResult<()> {
    sqlx::query(
        r#"WITH revoked AS (
               DELETE FROM session_access_tokens
               WHERE token = $1
               RETURNING session_id
           )
           UPDATE sessions AS session
           SET is_active = FALSE,
               last_activity_date = NOW()
           FROM revoked
           WHERE session.id = revoked.session_id"#,
    )
    .bind(token)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically delete access tokens and mark sessions inactive for `user_id`
/// (excluding `keep_session_id` when `Some`), returning affected
/// `(session_id, access_token)` pairs in a single CTE statement.
pub async fn revoke_for_user_except(
    pool: &PgPool,
    user_id: Uuid,
    keep_session_id: Option<&str>,
) -> AppResult<Vec<(String, Option<String>)>> {
    let rows = sqlx::query_as::<_, (String, Option<String>)>(
        r#"WITH revoked_tokens AS (
               DELETE FROM session_access_tokens AS tokens
               USING sessions
               WHERE tokens.session_id = sessions.id
                 AND sessions.user_id = $1
                 AND ($2::text IS NULL OR sessions.id <> $2)
               RETURNING tokens.session_id, tokens.token
           ),
           deactivated_sessions AS (
               UPDATE sessions
               SET is_active = FALSE,
                   now_playing_item_id = NULL,
                   now_playing_position_ticks = NULL,
                   last_activity_date = NOW()
               WHERE user_id = $1
                 AND ($2::text IS NULL OR id <> $2)
                 AND (is_active = TRUE OR id IN (SELECT session_id FROM revoked_tokens))
               RETURNING id
           )
           SELECT ds.id, rt.token
           FROM deactivated_sessions ds
           LEFT JOIN revoked_tokens rt ON rt.session_id = ds.id
           UNION
           SELECT rt.session_id, rt.token
           FROM revoked_tokens rt"#,
    )
    .bind(user_id)
    .bind(keep_session_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 批量更新多个 session 的 last_activity_date，并同步推进关联用户的
/// `users.last_activity_at`（单调递增，供后台 30s 批次任务调用）。
///
/// 锁顺序严格遵循 `users`（按 `id` 升序）→ `sessions`，与
/// `users::update_policy_and_revoke_sessions` 一致，避免并发死锁。
pub async fn touch_batch(pool: &PgPool, session_ids: &[String]) -> AppResult<()> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let user_ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT DISTINCT user_id
           FROM sessions
           WHERE id = ANY($1) AND user_id IS NOT NULL
           ORDER BY user_id"#,
    )
    .bind(session_ids)
    .fetch_all(&mut *tx)
    .await?;
    if !user_ids.is_empty() {
        sqlx::query(
            r#"WITH locked AS (
                   SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR UPDATE
               )
               UPDATE users AS u
               SET last_activity_at = GREATEST(COALESCE(u.last_activity_at, $2), $2)
               FROM locked
               WHERE u.id = locked.id"#,
        )
        .bind(&user_ids)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        r#"UPDATE sessions
           SET last_activity_date = GREATEST(COALESCE(last_activity_date, $2), $2)
           WHERE id = ANY($1)"#,
    )
    .bind(session_ids)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn delete_old(pool: &PgPool, older_than: DateTime<Utc>) -> AppResult<u64> {
    let result =
        sqlx::query("DELETE FROM sessions WHERE last_activity_date < $1 AND is_active = FALSE")
            .bind(older_than)
            .execute(pool)
            .await?;
    Ok(result.rows_affected())
}

pub async fn timeout_inactive(pool: &PgPool, cutoff: DateTime<Utc>) -> AppResult<Vec<String>> {
    let ids = sqlx::query_scalar::<_, String>(
        "UPDATE sessions SET is_active = FALSE WHERE is_active = TRUE AND last_activity_date < $1 RETURNING id",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

pub async fn update_capabilities(
    pool: &PgPool,
    session_id: &str,
    capabilities: &JsonValue,
) -> AppResult<()> {
    sqlx::query("UPDATE sessions SET capabilities = $2 WHERE id = $1")
        .bind(session_id)
        .bind(capabilities)
        .execute(pool)
        .await?;
    Ok(())
}
