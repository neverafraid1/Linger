//! Repository for libraries table.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::LibraryRow;

const SELECT_COLS: &str =
    r#"id, public_id, name, type as "type", paths, options, created_at, last_scan_at"#;

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<LibraryRow>> {
    let rows = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<LibraryRow>> {
    let row = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_public_id(pool: &PgPool, public_id: i64) -> AppResult<Option<LibraryRow>> {
    let row = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE public_id = $1"
    ))
    .bind(public_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn insert(
    pool: &PgPool,
    name: &str,
    library_type: &str,
    paths: &JsonValue,
    options: &JsonValue,
) -> AppResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO libraries (name, type, paths, options) VALUES ($1,$2,$3,$4) RETURNING id",
    )
    .bind(name)
    .bind(library_type)
    .bind(paths)
    .bind(options)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn update(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    paths: Option<&JsonValue>,
    options: Option<&JsonValue>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE libraries SET
               name = COALESCE($2, name),
               paths = COALESCE($3, paths),
               options = COALESCE($4, options)
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(name)
    .bind(paths)
    .bind(options)
    .execute(pool)
    .await?;
    Ok(())
}

/// Atomically read, mutate, and persist a library's `paths` and/or `options`
/// JSONB columns under a `FOR UPDATE` row lock so concurrent path/option edits
/// cannot lose updates.
///
/// Returns `Ok(None)` when the library row does not exist; `Ok(Some(changed))`
/// when found (where `changed` is `false` if `mutate` returned `Ok(None)`).
pub async fn update_locked_with<F>(pool: &PgPool, id: Uuid, mutate: F) -> AppResult<Option<bool>>
where
    F: FnOnce(&LibraryRow) -> AppResult<Option<(Option<JsonValue>, Option<JsonValue>)>>,
{
    let mut tx = pool.begin().await?;
    let Some(row) = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(None);
    };
    let Some((paths, options)) = mutate(&row)? else {
        tx.rollback().await?;
        return Ok(Some(false));
    };
    sqlx::query(
        r#"UPDATE libraries SET
               paths = COALESCE($2, paths),
               options = COALESCE($3, options)
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(paths)
    .bind(options)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(true))
}

pub async fn touch_scan(pool: &PgPool, id: Uuid) -> AppResult<()> {
    sqlx::query("UPDATE libraries SET last_scan_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically delete a library together with its polymorphic `images` rows
/// (both `'Library'` cover art and `'Entity'` artwork for media entities in
/// this library), returning removed paths for post-commit file cleanup.
pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    let removed_images: Vec<String> = sqlx::query_scalar(
        r#"DELETE FROM images
           WHERE (owner_type = 'Library' AND owner_id = $1)
              OR (owner_type = 'Entity' AND owner_id IN (
                  SELECT id FROM media_entities WHERE library_id = $1
              ))
           RETURNING path"#,
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(removed_images)
}

pub async fn find_by_path_prefix(pool: &PgPool, path: &str) -> AppResult<Option<LibraryRow>> {
    let row = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        r#"SELECT {SELECT_COLS} FROM libraries
           WHERE EXISTS (
               SELECT 1 FROM jsonb_array_elements_text(paths) AS p
               WHERE $1 LIKE p || '%'
           ) LIMIT 1"#
    ))
    .bind(path)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_options_and_type_for_version(
    pool: &PgPool,
    version_id: Uuid,
) -> AppResult<Option<(JsonValue, String)>> {
    let row = sqlx::query_as::<_, (JsonValue, String)>(
        "SELECT l.options, l.type FROM libraries l JOIN media_versions version ON version.library_id = l.id WHERE version.id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}
