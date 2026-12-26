//! Repository for libraries table.

use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::PgPool;

use crate::models::LibraryRow;

const SELECT_COLS: &str = r#"id, name, type as "type", paths, options, created_at, last_scan_at"#;

pub const SYSTEM_BOXSETS_OPTION_KEY: &str = "LinlangSystemBoxsets";
const SYSTEM_BOXSETS_ADVISORY_LOCK_KEY: i64 = 781_920_451;

pub fn is_boxsets_library(lib: &LibraryRow) -> bool {
    lib.r#type.eq_ignore_ascii_case("boxsets")
}

pub fn is_system_boxsets_library(lib: &LibraryRow) -> bool {
    is_boxsets_library(lib)
        && lib
            .options
            .get(SYSTEM_BOXSETS_OPTION_KEY)
            .and_then(JsonValue::as_bool)
            == Some(true)
        && lib.paths.as_array().is_some_and(Vec::is_empty)
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<LibraryRow>> {
    let rows = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn list_ids(pool: &PgPool) -> AppResult<Vec<i64>> {
    let ids = sqlx::query_scalar("SELECT id FROM libraries ORDER BY name")
        .fetch_all(pool)
        .await?;
    Ok(ids)
}

pub async fn list_ids_and_types(pool: &PgPool) -> AppResult<Vec<(i64, bool)>> {
    let rows = sqlx::query_as::<_, (i64, bool)>(
        r#"SELECT id,
                  (LOWER(type) = 'boxsets'
                   AND (CASE WHEN jsonb_typeof(options->'LinlangSystemBoxsets') = 'boolean'
                             THEN (options->>'LinlangSystemBoxsets')::boolean
                             ELSE FALSE END) IS TRUE
                   AND (CASE WHEN jsonb_typeof(paths) = 'array'
                             THEN jsonb_array_length(paths) = 0
                             ELSE FALSE END)) AS is_system_boxsets
             FROM libraries
            ORDER BY name"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Lazily materializes the top-level Emby `CollectionType: "boxsets"` ("合集")
/// library row once at least one collection exists in `collections`.
///
/// Returns `(Some(row), created)` when a `boxsets` library exists or was newly
/// inserted, or `(None, false)` when `collections` is empty so empty databases
/// remain clean.
pub async fn ensure_system_boxsets_library(pool: &PgPool) -> AppResult<(Option<LibraryRow>, bool)> {
    let existing = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE LOWER(type) = 'boxsets' ORDER BY id ASC LIMIT 1"
    ))
    .fetch_optional(pool)
    .await?;
    let has_collections: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections)")
        .fetch_one(pool)
        .await?;
    if let Some(row) = existing {
        if !has_collections && is_system_boxsets_library(&row) {
            return Ok((None, false));
        }
        return Ok((Some(row), false));
    }
    if !has_collections {
        return Ok((None, false));
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(SYSTEM_BOXSETS_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    if let Some(row) = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE LOWER(type) = 'boxsets' ORDER BY id ASC LIMIT 1"
    ))
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.commit().await?;
        return Ok((Some(row), false));
    }

    let still_has_collections: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections)")
            .fetch_one(&mut *tx)
            .await?;
    if !still_has_collections {
        tx.commit().await?;
        return Ok((None, false));
    }

    let system_options = serde_json::json!({ SYSTEM_BOXSETS_OPTION_KEY: true });
    let created = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "INSERT INTO libraries (name, type, paths, options) VALUES ('合集', 'boxsets', '[]'::jsonb, $1) RETURNING {SELECT_COLS}"
    ))
    .bind(&system_options)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((Some(created), true))
}

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<LibraryRow>> {
    let row = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE id = $1"
    ))
    .bind(id)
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
) -> AppResult<i64> {
    let id: i64 = sqlx::query_scalar(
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
    id: i64,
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

pub async fn update_virtual_library(
    pool: &PgPool,
    id: i64,
    name: &str,
    collection_type: &str,
    options: &JsonValue,
) -> AppResult<bool> {
    let result = sqlx::query(
        r#"UPDATE libraries
           SET name = $2,
               type = $3,
               paths = '[]'::jsonb,
               options = $4
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(name)
    .bind(collection_type)
    .bind(options)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Merge a public options replacement with state owned by the server.
/// Path edits supply their own rebuilt PathInfos. Only the migration writer
/// (which uses insert/update directly) may assign an import identity.
pub fn merge_library_options(previous: &JsonValue, mut replacement: JsonValue) -> JsonValue {
    let Some(options) = replacement.as_object_mut() else {
        return previous.clone();
    };
    if let Some(marker) = previous.get("LinlangEmbyImport") {
        options.insert("LinlangEmbyImport".into(), marker.clone());
    } else {
        options.remove("LinlangEmbyImport");
    }
    if let Some(system_boxsets) = previous.get(SYSTEM_BOXSETS_OPTION_KEY) {
        options.insert(SYSTEM_BOXSETS_OPTION_KEY.into(), system_boxsets.clone());
    } else {
        options.remove(SYSTEM_BOXSETS_OPTION_KEY);
    }
    let virtual_key = emby_core::virtual_library::VIRTUAL_LIBRARY_OPTION_KEY;
    if let Some(virtual_config) = previous.get(virtual_key) {
        options.insert(virtual_key.into(), virtual_config.clone());
    } else {
        options.remove(virtual_key);
    }
    if let Some(paths) = previous.get("PathInfos") {
        options.entry("PathInfos").or_insert_with(|| paths.clone());
    }
    replacement
}

/// Atomically read, mutate, and persist a library's `paths` and/or `options`
/// JSONB columns under a `FOR UPDATE` row lock inside an existing transaction.
///
/// Returns `Ok(None)` when the library row does not exist; `Ok(Some(changed))`
/// when found (where `changed` is `false` if `mutate` returned `Ok(None)`).
pub async fn update_locked_with_tx<F>(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: i64,
    mutate: F,
) -> AppResult<Option<bool>>
where
    F: FnOnce(&LibraryRow) -> AppResult<Option<(Option<JsonValue>, Option<JsonValue>)>>,
{
    let Some(row) = sqlx::query_as::<_, LibraryRow>(trusted_sql!(
        "SELECT {SELECT_COLS} FROM libraries WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let Some((paths, options)) = mutate(&row)? else {
        return Ok(Some(false));
    };
    let options = options.map(|replacement| merge_library_options(&row.options, replacement));
    sqlx::query(
        r#"UPDATE libraries SET
               paths = COALESCE($2, paths),
               options = COALESCE($3, options)
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(paths)
    .bind(options)
    .execute(&mut **tx)
    .await?;
    Ok(Some(true))
}

/// Atomically read, mutate, and persist a library's `paths` and/or `options`
/// JSONB columns under a `FOR UPDATE` row lock so concurrent path/option edits
/// cannot lose updates.
///
/// Returns `Ok(None)` when the library row does not exist; `Ok(Some(changed))`
/// when found (where `changed` is `false` if `mutate` returned `Ok(None)`).
pub async fn update_locked_with<F>(pool: &PgPool, id: i64, mutate: F) -> AppResult<Option<bool>>
where
    F: FnOnce(&LibraryRow) -> AppResult<Option<(Option<JsonValue>, Option<JsonValue>)>>,
{
    let mut tx = pool.begin().await?;
    let outcome = update_locked_with_tx(&mut tx, id, mutate).await?;
    if outcome == Some(true) {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(outcome)
}

pub async fn touch_scan(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query("UPDATE libraries SET last_scan_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically delete a library together with its polymorphic `images` rows
/// (both `'Library'` cover art and `'Entity'` artwork for media entities in
/// this library), returning removed paths for post-commit file cleanup.
pub async fn delete(pool: &PgPool, id: i64) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT id FROM libraries WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let entity_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM media_entities WHERE library_id = $1 ORDER BY id")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    // Delete library first (cascading media_entities) before deleting polymorphic
    // `images` rows so the global `media_entities -> images` lock order holds.
    sqlx::query("DELETE FROM libraries WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let removed_images: Vec<String> = sqlx::query_scalar(
        r#"DELETE FROM images
           WHERE (owner_type = 'Library' AND owner_id = $1)
              OR (owner_type = 'Entity' AND owner_id = ANY($2))
           RETURNING path"#,
    )
    .bind(id)
    .bind(&entity_ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(removed_images)
}

pub async fn get_options_and_type_for_version(
    pool: &PgPool,
    version_id: i64,
) -> AppResult<Option<(JsonValue, String)>> {
    let row = sqlx::query_as::<_, (JsonValue, String)>(
        "SELECT l.options, l.type FROM libraries l JOIN media_versions version ON version.library_id = l.id WHERE version.id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}
