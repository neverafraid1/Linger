//! Image record integrity and denormalized item image tags.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;

use futures_util::{StreamExt, stream};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, sqlx::FromRow)]
struct StoredImagePath {
    id: Uuid,
    owner_id: Uuid,
    owner_type: String,
    path: String,
}

#[derive(Debug, sqlx::FromRow)]
struct ImageTagRow {
    image_type: String,
    tag: String,
}

// Metadata refreshes verify only the canonical entity being processed. This
// keeps cache-filesystem work proportional to active work rather than doing a
// full catalogue sweep at every startup or library scan.
const IMAGE_PRUNE_METADATA_CONCURRENCY: usize = 8;

/// Remove stale image records for one canonical title before its metadata is
/// refreshed. Cache directories may be cleared independently from PostgreSQL;
/// the request path performs the same lazy repair when a client encounters a
/// missing file.
///
/// Limiting verification to one entity prevents a 500k-item catalogue from
/// issuing millions of filesystem metadata calls during server startup.
pub async fn prune_missing_files_for_entity(
    pool: &PgPool,
    entity_id: Uuid,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<StoredImagePath> = sqlx::query_as(
        r#"SELECT i.id, i.owner_id, i.owner_type, i.path
           FROM images i
           WHERE i.owner_type = 'Entity' AND i.owner_id = $1
           ORDER BY i.image_type, i.image_index"#,
    )
    .bind(entity_id)
    .fetch_all(pool)
    .await?;

    let missing: Vec<StoredImagePath> = stream::iter(rows)
        .map(|row| async move {
            match tokio::fs::metadata(&row.path).await {
                Ok(metadata) if metadata.is_file() => None,
                Ok(_) => Some(row),
                Err(error) if error.kind() == ErrorKind::NotFound => Some(row),
                Err(error) => {
                    tracing::warn!(
                        path = %row.path,
                        %error,
                        "Cannot verify stored image path; keeping the record"
                    );
                    None
                }
            }
        })
        .buffer_unordered(IMAGE_PRUNE_METADATA_CONCURRENCY)
        .filter_map(|row| async move { row })
        .collect()
        .await;

    if missing.is_empty() {
        return Ok(0);
    }

    let image_ids: Vec<Uuid> = missing.iter().map(|row| row.id).collect();
    let affected_items: HashSet<Uuid> = missing
        .iter()
        .filter(|row| row.owner_type == "Entity")
        .map(|row| row.owner_id)
        .collect();

    let mut transaction = pool.begin().await?;
    let removed = sqlx::query("DELETE FROM images WHERE id = ANY($1)")
        .bind(&image_ids)
        .execute(&mut *transaction)
        .await?
        .rows_affected();

    for entity_id in affected_items {
        sync_entity_image_tags_in_transaction(&mut transaction, entity_id).await?;
    }
    transaction.commit().await?;
    Ok(removed)
}

/// Delete one image record after its file was observed missing at request time.
pub async fn delete_missing_file_record(
    pool: &PgPool,
    image_id: Uuid,
    owner_type: &str,
    owner_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut transaction = pool.begin().await?;
    let removed =
        sqlx::query("DELETE FROM images WHERE id = $1 AND owner_type = $2 AND owner_id = $3")
            .bind(image_id)
            .bind(owner_type)
            .bind(owner_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;

    if removed && owner_type == "Entity" {
        sync_entity_image_tags_in_transaction(&mut transaction, owner_id).await?;
    }
    transaction.commit().await?;
    Ok(removed)
}

pub async fn sync_item_image_tags(pool: &PgPool, item_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"WITH target AS (
               SELECT entity_id FROM media_versions WHERE id = $1
           ), image_rows AS (
               SELECT image.owner_id, image.image_type, image.image_index, image.tag
               FROM images AS image
               JOIN target ON target.entity_id = image.owner_id
               WHERE image.owner_type = 'Entity'
           ), primary_tags AS (
               SELECT owner_id,
                      jsonb_object_agg(image_type, tag ORDER BY image_index) AS image_tags
               FROM (
                   SELECT DISTINCT ON (owner_id, image_type) owner_id, image_type, image_index, tag
                   FROM image_rows
                   WHERE lower(image_type) <> 'backdrop'
                   ORDER BY owner_id, image_type, image_index
               ) AS first_per_type
               GROUP BY owner_id
           ), backdrop_tags AS (
               SELECT owner_id, jsonb_agg(tag ORDER BY image_index) AS backdrop_image_tags
               FROM image_rows
               WHERE lower(image_type) = 'backdrop'
               GROUP BY owner_id
           )
           UPDATE media_entities AS entity
           SET image_tags = COALESCE(primary_tags.image_tags, '{}'::jsonb),
               backdrop_image_tags = COALESCE(backdrop_tags.backdrop_image_tags, '[]'::jsonb),
               date_modified = NOW()
           FROM target
           LEFT JOIN primary_tags ON primary_tags.owner_id = target.entity_id
           LEFT JOIN backdrop_tags ON backdrop_tags.owner_id = target.entity_id
           WHERE entity.id = target.entity_id"#,
    )
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Refresh denormalized artwork tags for a canonical media entity.
pub async fn sync_entity_image_tags(pool: &PgPool, entity_id: Uuid) -> Result<(), sqlx::Error> {
    sync_entity_image_tags_many(pool, &[entity_id]).await
}

/// Refresh artwork tags for a bounded batch of canonical entities.  Importers
/// can touch tens of thousands of Emby records; issuing one transaction per
/// image would turn an otherwise sequential file copy into a database storm.
pub async fn sync_entity_image_tags_many(
    pool: &PgPool,
    entity_ids: &[Uuid],
) -> Result<(), sqlx::Error> {
    if entity_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"WITH selected AS (
               SELECT DISTINCT UNNEST($1::uuid[]) AS entity_id
           ), image_rows AS (
               SELECT image.owner_id, image.image_type, image.image_index, image.tag
               FROM images AS image
               JOIN selected ON selected.entity_id = image.owner_id
               WHERE image.owner_type = 'Entity'
           ), primary_tags AS (
               SELECT owner_id,
                      jsonb_object_agg(image_type, tag ORDER BY image_index) AS image_tags
               FROM (
                   SELECT DISTINCT ON (owner_id, image_type) owner_id, image_type, image_index, tag
                   FROM image_rows
                   WHERE lower(image_type) <> 'backdrop'
                   ORDER BY owner_id, image_type, image_index
               ) AS first_per_type
               GROUP BY owner_id
           ), backdrop_tags AS (
               SELECT owner_id, jsonb_agg(tag ORDER BY image_index) AS backdrop_image_tags
               FROM image_rows
               WHERE lower(image_type) = 'backdrop'
               GROUP BY owner_id
           )
           UPDATE media_entities AS entity
           SET image_tags = COALESCE(primary_tags.image_tags, '{}'::jsonb),
               backdrop_image_tags = COALESCE(backdrop_tags.backdrop_image_tags, '[]'::jsonb),
               date_modified = NOW()
           FROM selected
           LEFT JOIN primary_tags ON primary_tags.owner_id = selected.entity_id
           LEFT JOIN backdrop_tags ON backdrop_tags.owner_id = selected.entity_id
           WHERE entity.id = selected.entity_id"#,
    )
    .bind(entity_ids)
    .execute(pool)
    .await?;
    Ok(())
}

async fn sync_entity_image_tags_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: Uuid,
) -> Result<(), sqlx::Error> {
    let rows: Vec<ImageTagRow> = sqlx::query_as(
        r#"SELECT image_type, tag
           FROM images
           WHERE owner_type = 'Entity' AND owner_id = $1
           ORDER BY image_type, image_index"#,
    )
    .bind(entity_id)
    .fetch_all(&mut **transaction)
    .await?;

    let mut image_tags = HashMap::new();
    let mut backdrop_tags = Vec::new();
    for row in rows {
        if row.image_type.eq_ignore_ascii_case("Backdrop") {
            backdrop_tags.push(row.tag);
        } else {
            image_tags.entry(row.image_type).or_insert(row.tag);
        }
    }

    sqlx::query(
        "UPDATE media_entities SET image_tags = $2, backdrop_image_tags = $3, date_modified = NOW() WHERE id = $1",
    )
    .bind(entity_id)
    .bind(serde_json::to_value(image_tags).unwrap_or_else(|_| json!({})))
    .bind(serde_json::to_value(backdrop_tags).unwrap_or_else(|_| json!([])))
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// List `(owner_id, image_type, tag)` rows ordered by `(owner_id, image_type, image_index)`
/// for a batch of owners of the same `owner_type` (e.g. `'Collection'`, `'Library'`).
pub async fn list_owner_image_tags(
    pool: &PgPool,
    owner_type: &str,
    owner_ids: &[Uuid],
) -> emby_core::error::AppResult<Vec<(Uuid, String, String)>> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        r#"SELECT owner_id, image_type, tag
           FROM images
           WHERE owner_type = $1 AND owner_id = ANY($2)
           ORDER BY owner_id, image_type, image_index"#,
    )
    .bind(owner_type)
    .bind(owner_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OwnerPrimaryImageRow {
    pub owner_id: Uuid,
    pub tag: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

pub async fn list_owner_primary_images(
    pool: &PgPool,
    owner_type: &str,
    owner_ids: &[Uuid],
) -> emby_core::error::AppResult<Vec<OwnerPrimaryImageRow>> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<OwnerPrimaryImageRow> = sqlx::query_as(
        r#"SELECT owner_id, tag, width, height
           FROM images
           WHERE owner_type = $1
             AND owner_id = ANY($2)
             AND lower(image_type) = 'primary'
             AND image_index = 0"#,
    )
    .bind(owner_type)
    .bind(owner_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_owner_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    image_index: i32,
) -> emby_core::error::AppResult<Option<crate::models::ImageRow>> {
    let row = sqlx::query_as::<_, crate::models::ImageRow>(
        r#"SELECT id, owner_id, owner_type, image_type, image_index, path, tag, width, height, size, format
           FROM images
           WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn delete_owner_images(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    image_index: Option<i32>,
) -> emby_core::error::AppResult<Vec<String>> {
    if owner_type == "Entity" {
        let mut tx = pool.begin().await?;
        let paths: Vec<String> = if let Some(index) = image_index {
            sqlx::query_scalar(
                "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4 RETURNING path",
            )
            .bind(owner_type)
            .bind(owner_id)
            .bind(image_type)
            .bind(index)
            .fetch_all(&mut *tx)
            .await?
        } else {
            sqlx::query_scalar(
                "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 RETURNING path",
            )
            .bind(owner_type)
            .bind(owner_id)
            .bind(image_type)
            .fetch_all(&mut *tx)
            .await?
        };
        sync_entity_image_tags_in_transaction(&mut tx, owner_id).await?;
        tx.commit().await?;
        return Ok(paths);
    }

    let paths: Vec<String> = if let Some(index) = image_index {
        sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4 RETURNING path",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(image_type)
        .bind(index)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_scalar(
            "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 RETURNING path",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(image_type)
        .fetch_all(pool)
        .await?
    };
    Ok(paths)
}

pub async fn delete_all_owner_images(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
) -> emby_core::error::AppResult<Vec<String>> {
    let paths: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 RETURNING path",
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(pool)
    .await?;
    Ok(paths)
}

pub async fn list_owner_images_ordered(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
) -> emby_core::error::AppResult<Vec<crate::models::ImageRow>> {
    let rows = sqlx::query_as::<_, crate::models::ImageRow>(
        r#"SELECT id, owner_id, owner_type, image_type, image_index, path, tag, width, height, size, format
           FROM images
           WHERE owner_type = $1 AND owner_id = $2
           ORDER BY CASE lower(image_type)
               WHEN 'primary' THEN 0
               WHEN 'art' THEN 1
               WHEN 'banner' THEN 2
               WHEN 'disc' THEN 3
               WHEN 'logo' THEN 4
               WHEN 'thumb' THEN 5
               WHEN 'backdrop' THEN 6
               ELSE 100
           END, image_index"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn swap_owner_image_index(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    index: i32,
    new_index: i32,
) -> emby_core::error::AppResult<bool> {
    let temp_index = i32::MIN;
    let mut tx = pool.begin().await?;
    // Serialize swaps for this owner/image_type so concurrent swaps cannot
    // collide on the temporary sentinel index or deadlock on reversed pairs.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("owner-images:{owner_type}:{owner_id}:{image_type}"))
        .execute(&mut *tx)
        .await?;
    let _: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 ORDER BY image_index FOR UPDATE",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .fetch_all(&mut *tx)
    .await?;

    let updated = sqlx::query(
        "UPDATE images SET image_index = $5 WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(index)
    .bind(temp_index)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    if index != new_index {
        sqlx::query(
            "UPDATE images SET image_index = $5 WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(image_type)
        .bind(new_index)
        .bind(index)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE images SET image_index = $5 WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(temp_index)
    .bind(new_index)
    .execute(&mut *tx)
    .await?;
    if owner_type == "Entity" {
        sync_entity_image_tags_in_transaction(&mut tx, owner_id).await?;
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn list_owner_primary_tags(
    pool: &PgPool,
    owner_type: &str,
    owner_ids: &[Uuid],
    case_insensitive: bool,
) -> emby_core::error::AppResult<Vec<(Uuid, String)>> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = if case_insensitive {
        r#"SELECT owner_id, tag
           FROM images
           WHERE owner_type = $1
             AND owner_id = ANY($2)
             AND lower(image_type) = 'primary'
             AND image_index = 0"#
    } else {
        r#"SELECT owner_id, tag
           FROM images
           WHERE owner_type = $1
             AND image_type = 'Primary'
             AND image_index = 0
             AND owner_id = ANY($2)"#
    };
    let rows: Vec<(Uuid, String)> = sqlx::query_as(sql)
        .bind(owner_type)
        .bind(owner_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

pub async fn get_owner_image_path_and_tag(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    image_index: i32,
) -> emby_core::error::AppResult<Option<(String, String)>> {
    let row = sqlx::query_as::<_, (String, String)>(
        r#"SELECT path, tag FROM images
           WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_dimensions_by_path(
    pool: &PgPool,
    path: &str,
) -> emby_core::error::AppResult<Option<(Option<i32>, Option<i32>)>> {
    let row = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        "SELECT width, height FROM images WHERE path = $1 AND width IS NOT NULL AND height IS NOT NULL LIMIT 1",
    )
    .bind(path)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_owner_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: Uuid,
    image_type: &str,
    image_index: i32,
    path: &str,
    tag: &str,
    width: Option<i32>,
    height: Option<i32>,
    size: i64,
    format: &str,
) -> emby_core::error::AppResult<()> {
    if owner_type == "Entity" {
        let mut tx = pool.begin().await?;
        sqlx::query(
            r#"INSERT INTO images (owner_type, owner_id, image_type, image_index, path, tag, width, height, size, format)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
               ON CONFLICT (owner_type, owner_id, image_type, image_index)
               DO UPDATE SET path=$5, tag=$6, width=$7, height=$8, size=$9, format=$10"#,
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(image_type)
        .bind(image_index)
        .bind(path)
        .bind(tag)
        .bind(width)
        .bind(height)
        .bind(size)
        .bind(format)
        .execute(&mut *tx)
        .await?;
        sync_entity_image_tags_in_transaction(&mut tx, owner_id).await?;
        tx.commit().await?;
        return Ok(());
    }

    sqlx::query(
        r#"INSERT INTO images (owner_type, owner_id, image_type, image_index, path, tag, width, height, size, format)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
           ON CONFLICT (owner_type, owner_id, image_type, image_index)
           DO UPDATE SET path=$5, tag=$6, width=$7, height=$8, size=$9, format=$10"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(image_index)
    .bind(path)
    .bind(tag)
    .bind(width)
    .bind(height)
    .bind(size)
    .bind(format)
    .execute(pool)
    .await?;
    Ok(())
}

/// List every cached artwork path currently referenced by either `images` or `people`
/// for periodic orphaned-cache pruning.
pub async fn list_all_referenced_paths(pool: &PgPool) -> emby_core::error::AppResult<Vec<String>> {
    let paths: Vec<String> = sqlx::query_scalar(
        r#"SELECT path FROM images
           UNION ALL
           SELECT image_path FROM people
            WHERE image_path IS NOT NULL AND image_path <> ''"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(paths)
}
