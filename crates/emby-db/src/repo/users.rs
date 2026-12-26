//! Repository for users table.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::UserRow;

const SELECT_COLS: &str = "id, name, password_hash, policy, configuration, is_disabled, created_at, last_login_at, last_activity_at";

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<UserRow>> {
    let row = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM users WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Returns only the fields needed when rendering a batch of related records.
/// Avoid loading password hashes and policy JSON for session-list display.
pub async fn get_names_by_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<(Uuid, String)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM users WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get_by_name(pool: &PgPool, name: &str) -> AppResult<Option<UserRow>> {
    let row = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM users WHERE LOWER(name) = LOWER($1)"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<UserRow>> {
    let rows = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM users ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_public(pool: &PgPool) -> AppResult<Vec<UserRow>> {
    let rows = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM users \
         WHERE is_disabled = FALSE \
           AND COALESCE(policy->'IsHidden', 'false'::jsonb) <> 'true'::jsonb \
         ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn name_exists(pool: &PgPool, name: &str) -> AppResult<bool> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE LOWER(name) = LOWER($1)")
        .bind(name)
        .fetch_one(pool)
        .await?;
    Ok(count > 0)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MigrationTargetUserRow {
    pub id: Uuid,
    pub name: String,
    pub policy: JsonValue,
    pub is_disabled: bool,
    pub source_server_id: Option<String>,
    pub source_user_id: Option<String>,
}

pub async fn list_migration_targets(pool: &PgPool) -> AppResult<Vec<MigrationTargetUserRow>> {
    let rows = sqlx::query_as::<_, MigrationTargetUserRow>(
        r#"SELECT id, name, policy, is_disabled, source_server_id, source_user_id
             FROM users
            ORDER BY name"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn find_by_source_identity(
    pool: &PgPool,
    source_server_id: &str,
    source_user_id: &str,
) -> AppResult<Option<UserRow>> {
    let row = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM users WHERE source_server_id = $1 AND source_user_id = $2"
    ))
    .bind(source_server_id)
    .bind(source_user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn find_ids_by_source_identities(
    pool: &PgPool,
    source_server_id: &str,
    source_user_ids: &[String],
) -> AppResult<std::collections::HashMap<String, Uuid>> {
    if source_user_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(String, Uuid)> = sqlx::query_as(
        r#"SELECT source_user_id, id
             FROM users
            WHERE source_server_id = $1
              AND source_user_id = ANY($2)"#,
    )
    .bind(source_server_id)
    .bind(source_user_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

pub async fn insert_imported(
    pool: &PgPool,
    name: &str,
    password_hash: &str,
    policy: &JsonValue,
    configuration: &JsonValue,
    source_server_id: &str,
    source_user_id: &str,
) -> AppResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO users (
               name, password_hash, policy, configuration, is_disabled,
               source_server_id, source_user_id
           )
           VALUES (
               $1, $2, $3, $4,
               CASE
                   WHEN jsonb_typeof($3->'IsDisabled') = 'boolean'
                   THEN ($3->>'IsDisabled')::boolean
                   ELSE FALSE
               END,
               $5, $6
           )
           RETURNING id"#,
    )
    .bind(name)
    .bind(password_hash)
    .bind(policy)
    .bind(configuration)
    .bind(source_server_id)
    .bind(source_user_id)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

async fn insert_user_row<'e, E>(
    executor: E,
    name: &str,
    password_hash: &str,
    policy: &JsonValue,
    configuration: &JsonValue,
) -> AppResult<UserRow>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let row = sqlx::query_as::<_, UserRow>(trusted_sql!(
        r#"INSERT INTO users (name, password_hash, policy, configuration, is_disabled)
           VALUES (
               $1, $2, $3, $4,
               CASE
                   WHEN jsonb_typeof($3->'IsDisabled') = 'boolean'
                   THEN ($3->>'IsDisabled')::boolean
                   ELSE FALSE
               END
           )
           RETURNING {SELECT_COLS}"#
    ))
    .bind(name)
    .bind(password_hash)
    .bind(policy)
    .bind(configuration)
    .fetch_one(executor)
    .await?;
    Ok(row)
}

pub async fn insert(
    pool: &PgPool,
    name: &str,
    password_hash: &str,
    policy: &JsonValue,
    configuration: &JsonValue,
) -> AppResult<Uuid> {
    Ok(
        insert_user_row(pool, name, password_hash, policy, configuration)
            .await?
            .id,
    )
}

/// Atomically create a user and optionally copy `user_item_data` playstate
/// from another user in a single transaction.
pub async fn create_with_optional_playstate_copy(
    pool: &PgPool,
    name: &str,
    password_hash: &str,
    policy: &JsonValue,
    configuration: &JsonValue,
    copy_playstate_from: Option<Uuid>,
) -> AppResult<UserRow> {
    let Some(source_user_id) = copy_playstate_from else {
        return insert_user_row(pool, name, password_hash, policy, configuration).await;
    };
    let mut tx = pool.begin().await?;
    let row = insert_user_row(&mut *tx, name, password_hash, policy, configuration).await?;
    sqlx::query(
        r#"INSERT INTO user_item_data (
                user_id, data_key, playback_position_ticks, play_count,
                is_favorite, played, last_played_date, rating, hide_from_resume,
                playback_position_updated_at
            )
            SELECT $2, data_key, playback_position_ticks, play_count,
                   is_favorite, played, last_played_date, rating, hide_from_resume,
                   playback_position_updated_at
            FROM user_item_data
            WHERE user_id = $1"#,
    )
    .bind(source_user_id)
    .bind(row.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

pub async fn update_password(pool: &PgPool, id: Uuid, password_hash: &str) -> AppResult<()> {
    sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
        .bind(id)
        .bind(password_hash)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn update_policy(pool: &PgPool, id: Uuid, policy: &JsonValue) -> AppResult<()> {
    persist_user_json(pool, id, UserJsonUpdate::Policy(policy))
        .await
        .map(|_| ())
}

/// Atomically set `policy.AuthenticationProviderId` in PostgreSQL without
/// overwriting any other concurrent `policy` JSONB fields. Returns `Some(UserRow)`
/// when the field was missing or distinct and was updated, or `None` when no
/// update was needed (or the user no longer exists).
pub async fn ensure_authentication_provider_id(
    pool: &PgPool,
    id: Uuid,
    provider_id: &str,
) -> AppResult<Option<UserRow>> {
    let row = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "UPDATE users \
         SET policy = jsonb_set( \
             CASE WHEN jsonb_typeof(policy) = 'object' THEN policy ELSE '{{}}'::jsonb END, \
             '{{AuthenticationProviderId}}', \
             to_jsonb($2::text), \
             true \
         ) \
         WHERE id = $1 \
           AND ( \
               jsonb_typeof(policy) <> 'object' \
               OR policy->>'AuthenticationProviderId' IS DISTINCT FROM $2 \
           ) \
         RETURNING {SELECT_COLS}"
    ))
    .bind(id)
    .bind(provider_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

enum UserJsonUpdate<'a> {
    Policy(&'a JsonValue),
    Configuration(&'a JsonValue, Option<&'a str>),
}

async fn persist_user_json<'e, E>(
    executor: E,
    id: Uuid,
    update: UserJsonUpdate<'_>,
) -> AppResult<Option<UserRow>>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let (assignment, value, name) = match update {
        UserJsonUpdate::Policy(policy) => (
            "policy = $2, is_disabled = CASE WHEN jsonb_typeof($2->'IsDisabled') = 'boolean'
                THEN ($2->>'IsDisabled')::boolean ELSE FALSE END",
            policy,
            None,
        ),
        UserJsonUpdate::Configuration(config, name) => (
            "configuration = $2, name = COALESCE($3, name)",
            config,
            Some(name),
        ),
    };
    let mut query = sqlx::query_as::<_, UserRow>(trusted_sql!(
        "UPDATE users SET {assignment} WHERE id = $1 RETURNING {SELECT_COLS}"
    ))
    .bind(id)
    .bind(value);
    if let Some(name) = name {
        query = query.bind(name);
    }
    Ok(query.fetch_optional(executor).await?)
}

pub enum UpdateUserPolicyResult {
    Updated(UserRow),
    NotFound,
    LastActiveAdmin,
}

pub enum DeleteUserResult {
    Deleted(Vec<String>),
    NotFound,
    LastActiveAdmin,
}

const INITIAL_ADMIN_LOCK_ID: i64 = 5_274_103_641_991;

async fn begin_admin_transaction(
    pool: &PgPool,
) -> AppResult<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(INITIAL_ADMIN_LOCK_ID)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn locked_user_policy(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> AppResult<Option<(bool, JsonValue)>> {
    let row = sqlx::query_as("SELECT is_disabled, policy FROM users WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row)
}

fn user_is_active_admin(is_disabled: bool, policy: &JsonValue) -> bool {
    let policy_disabled = policy
        .get("IsDisabled")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let policy_admin = policy
        .get("IsAdministrator")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    !is_disabled && !policy_disabled && policy_admin
}

async fn has_other_active_admin(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    excluded_user_id: Uuid,
) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1
               FROM users
               WHERE id <> $1
                 AND is_disabled = FALSE
                 AND COALESCE(policy->'IsDisabled', 'false'::jsonb) <> 'true'::jsonb
                 AND COALESCE(policy->'IsAdministrator', 'false'::jsonb) = 'true'::jsonb
           )"#,
    )
    .bind(excluded_user_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

async fn apply_policy_and_revoke_sessions_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    policy: &JsonValue,
    revoke_all_tokens: bool,
    enabled_devices: Option<&[String]>,
) -> AppResult<UserRow> {
    let row = persist_user_json(&mut **tx, id, UserJsonUpdate::Policy(policy))
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;

    if revoke_all_tokens {
        sqlx::query(
            r#"WITH revoked AS (
                   DELETE FROM session_access_tokens AS tokens
                   USING sessions
                   WHERE tokens.session_id = sessions.id
                     AND sessions.user_id = $1
                   RETURNING tokens.session_id
               )
               UPDATE sessions
               SET is_active = FALSE,
                   now_playing_item_id = NULL,
                   now_playing_position_ticks = NULL
               WHERE user_id = $1
                  OR id IN (SELECT session_id FROM revoked)"#,
        )
        .bind(id)
        .execute(&mut **tx)
        .await?;
    } else if let Some(allowed_devices) = enabled_devices {
        sqlx::query(
            r#"WITH revoked AS (
                   DELETE FROM session_access_tokens AS tokens
                   USING sessions
                   WHERE tokens.session_id = sessions.id
                     AND sessions.user_id = $1
                     AND NOT (sessions.device_id = ANY($2))
                   RETURNING tokens.session_id
               )
               UPDATE sessions
               SET is_active = FALSE,
                   now_playing_item_id = NULL,
                   now_playing_position_ticks = NULL
               WHERE (user_id = $1 AND NOT (device_id = ANY($2)))
                  OR id IN (SELECT session_id FROM revoked)"#,
        )
        .bind(id)
        .bind(allowed_devices)
        .execute(&mut **tx)
        .await?;
    }
    Ok(row)
}

/// Atomically persist a policy update while guaranteeing the server never loses
/// its last remaining active administrator under concurrent updates.
pub async fn update_policy_and_revoke_sessions_guarded(
    pool: &PgPool,
    id: Uuid,
    policy: &JsonValue,
    revoke_all_tokens: bool,
    enabled_devices: Option<&[String]>,
) -> AppResult<UpdateUserPolicyResult> {
    let mut tx = begin_admin_transaction(pool).await?;
    let Some((current_disabled, current_policy)) = locked_user_policy(&mut tx, id).await? else {
        tx.rollback().await?;
        return Ok(UpdateUserPolicyResult::NotFound);
    };

    let currently_active_admin = user_is_active_admin(current_disabled, &current_policy);
    let next_is_active_admin = user_is_active_admin(false, policy);
    if currently_active_admin
        && !next_is_active_admin
        && !has_other_active_admin(&mut tx, id).await?
    {
        tx.rollback().await?;
        return Ok(UpdateUserPolicyResult::LastActiveAdmin);
    }

    let row = apply_policy_and_revoke_sessions_in_tx(
        &mut tx,
        id,
        policy,
        revoke_all_tokens,
        enabled_devices,
    )
    .await?;
    tx.commit().await?;
    Ok(UpdateUserPolicyResult::Updated(row))
}

/// Atomically read, mutate, and persist a user's `configuration` JSONB under a
/// `FOR UPDATE` row lock so concurrent settings/preference writers cannot
/// clobber each other's fields. Returns `Ok(false)` if the user does not exist.
pub async fn update_configuration_with<F>(pool: &PgPool, id: Uuid, mutate: F) -> AppResult<bool>
where
    F: FnOnce(&mut JsonValue),
{
    update_name_and_configuration_with(pool, id, None, mutate).await
}

/// Atomically update a user's optional display name and configuration under a
/// `FOR UPDATE` row lock. Returns `Ok(false)` if the user does not exist.
pub async fn update_name_and_configuration_with<F>(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    mutate: F,
) -> AppResult<bool>
where
    F: FnOnce(&mut JsonValue),
{
    let mut tx = pool.begin().await?;
    let Some(mut configuration): Option<JsonValue> =
        sqlx::query_scalar("SELECT configuration FROM users WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };
    mutate(&mut configuration);
    let updated = persist_user_json(
        &mut *tx,
        id,
        UserJsonUpdate::Configuration(&configuration, name),
    )
    .await?;
    tx.commit().await?;
    Ok(updated.is_some())
}

pub async fn touch_login(pool: &PgPool, id: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE users SET last_login_at = NOW(), last_activity_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn delete_user_and_images_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> AppResult<Vec<String>> {
    let mut removed_images: Vec<String> =
        sqlx::query_scalar("DELETE FROM user_images WHERE user_id = $1 RETURNING path")
            .bind(id)
            .fetch_all(&mut **tx)
            .await?;
    let removed_collection_images: Vec<String> = sqlx::query_scalar(
        r#"DELETE FROM images
           WHERE owner_type = 'Collection'
             AND owner_id IN (SELECT id FROM collections WHERE user_id = $1)
           RETURNING path"#,
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    removed_images.extend(removed_collection_images);
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(removed_images)
}

/// Atomically delete a user and its polymorphic `images` rows, returning the
/// removed image paths for post-commit unreferenced file cleanup.
pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    let removed_images = delete_user_and_images_in_tx(&mut tx, id).await?;
    tx.commit().await?;
    Ok(removed_images)
}

/// Atomically delete a user and its polymorphic `images` rows while refusing to
/// remove the server's last remaining active administrator.
pub async fn delete_guarded(pool: &PgPool, id: Uuid) -> AppResult<DeleteUserResult> {
    let mut tx = begin_admin_transaction(pool).await?;
    let Some((is_disabled, policy)) = locked_user_policy(&mut tx, id).await? else {
        tx.rollback().await?;
        return Ok(DeleteUserResult::NotFound);
    };
    if user_is_active_admin(is_disabled, &policy) && !has_other_active_admin(&mut tx, id).await? {
        tx.rollback().await?;
        return Ok(DeleteUserResult::LastActiveAdmin);
    }
    let removed_images = delete_user_and_images_in_tx(&mut tx, id).await?;
    tx.commit().await?;
    Ok(DeleteUserResult::Deleted(removed_images))
}

pub enum InitialAdminCreateResult {
    Created(Uuid),
    AlreadyInitialized,
    DuplicateUsername,
}

pub async fn get_policy(pool: &PgPool, id: Uuid) -> AppResult<Option<JsonValue>> {
    Ok(sqlx::query_scalar("SELECT policy FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

pub async fn get_name_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<String>> {
    let name = sqlx::query_scalar::<_, String>("SELECT name FROM users WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(name)
}

/// Read, evaluate, and update the persisted `forgot_password_pin` JSON payload
/// under a transaction-scoped advisory lock so concurrent requests cannot race.
pub async fn update_password_reset_pin_state<F>(pool: &PgPool, updater: F) -> AppResult<String>
where
    F: FnOnce(Option<String>) -> AppResult<String>,
{
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('forgot_password_pin'))")
        .execute(&mut *tx)
        .await?;
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT value FROM server_settings WHERE key = 'forgot_password_pin' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let encoded = updater(existing)?;
    sqlx::query(
        r#"INSERT INTO server_settings (key, value, updated_at)
           VALUES ('forgot_password_pin', $1, NOW())
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()"#,
    )
    .bind(&encoded)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(encoded)
}

pub enum PasswordResetRedeemDecision {
    InvalidDelete,
    FailedUpdate(String),
    ClearPasswords(Vec<Uuid>),
}

pub enum PasswordResetRedeemResult {
    NoActivePin,
    DeletedInvalidOrExhausted,
    FailedAttemptRecorded,
    ResetUsers(Vec<String>),
}

/// Atomically evaluate a password-reset PIN submission under the advisory lock,
/// either clearing the target users' passwords or recording/deleting failed attempts.
pub async fn redeem_password_reset_pin_state<F>(
    pool: &PgPool,
    evaluator: F,
) -> AppResult<PasswordResetRedeemResult>
where
    F: FnOnce(String) -> AppResult<PasswordResetRedeemDecision>,
{
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('forgot_password_pin'))")
        .execute(&mut *tx)
        .await?;
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT value FROM server_settings WHERE key = 'forgot_password_pin' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(raw) = raw else {
        tx.rollback().await?;
        return Ok(PasswordResetRedeemResult::NoActivePin);
    };

    match evaluator(raw)? {
        PasswordResetRedeemDecision::InvalidDelete => {
            sqlx::query("DELETE FROM server_settings WHERE key = 'forgot_password_pin'")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(PasswordResetRedeemResult::DeletedInvalidOrExhausted)
        }
        PasswordResetRedeemDecision::FailedUpdate(encoded) => {
            sqlx::query(
                "UPDATE server_settings SET value = $1, updated_at = NOW() WHERE key = 'forgot_password_pin'",
            )
            .bind(encoded)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(PasswordResetRedeemResult::FailedAttemptRecorded)
        }
        PasswordResetRedeemDecision::ClearPasswords(user_ids) => {
            let empty_password_hash = String::new();
            let mut reset_targets = Vec::new();
            for user_id in user_ids {
                if let Some((uid, user_name)) =
                    sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM users WHERE id = $1")
                        .bind(user_id)
                        .fetch_optional(&mut *tx)
                        .await?
                {
                    reset_targets.push((uid, user_name));
                }
            }
            for (uid, _) in &reset_targets {
                sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1")
                    .bind(uid)
                    .bind(&empty_password_hash)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("DELETE FROM server_settings WHERE key = 'forgot_password_pin'")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(PasswordResetRedeemResult::ResetUsers(
                reset_targets.into_iter().map(|(_, name)| name).collect(),
            ))
        }
    }
}

pub async fn exists_any(pool: &PgPool) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

/// Atomically create the first administrator account under a transaction-scoped
/// advisory lock so concurrent first-run setup calls cannot create two admins.
pub async fn create_initial_admin(
    pool: &PgPool,
    username: &str,
    password_hash: &str,
    policy: &JsonValue,
    configuration: &JsonValue,
) -> AppResult<InitialAdminCreateResult> {
    let mut transaction = begin_admin_transaction(pool).await?;
    let has_existing_user: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users)")
        .fetch_one(&mut *transaction)
        .await?;
    if has_existing_user {
        return Ok(InitialAdminCreateResult::AlreadyInitialized);
    }
    let duplicate_name: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE LOWER(name) = LOWER($1))")
            .bind(username)
            .fetch_one(&mut *transaction)
            .await?;
    if duplicate_name {
        return Ok(InitialAdminCreateResult::DuplicateUsername);
    }
    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (name, password_hash, policy, configuration) VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(username)
    .bind(password_hash)
    .bind(policy)
    .bind(configuration)
    .fetch_one(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(InitialAdminCreateResult::Created(user_id))
}
