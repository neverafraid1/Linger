//! Image record integrity and denormalized item image tags.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;

use futures_util::{StreamExt, stream};
use serde_json::json;
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

pub async fn unreferenced_paths<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    paths: &[String],
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        r#"SELECT DISTINCT candidate.path
           FROM UNNEST($1::text[]) AS candidate(path)
           WHERE NULLIF(candidate.path, '') IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM images image WHERE image.path = candidate.path)
             AND NOT EXISTS (
                 SELECT 1 FROM user_images user_image
                  WHERE user_image.path = candidate.path
             )
             AND NOT EXISTS (
                 SELECT 1 FROM people person
                  WHERE person.image_path = candidate.path
                    AND person.image_path IS NOT NULL
                    AND person.image_path <> ''
             )"#,
    )
    .bind(paths)
    .fetch_all(executor)
    .await
}

#[derive(Debug, sqlx::FromRow)]
struct StoredImagePath {
    id: i64,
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
    entity_id: i64,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<StoredImagePath> = sqlx::query_as(
        r#"SELECT i.id, i.path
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

    let (image_ids, paths): (Vec<_>, Vec<_>) =
        missing.into_iter().map(|row| (row.id, row.path)).unzip();
    let mut tx = pool.begin().await?;
    let owner_exists = lock_image_owner_exists(&mut tx, "Entity", entity_id).await?;
    let types: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images i USING UNNEST($1::bigint[], $2::text[]) AS missing(id, path)
         WHERE i.id = missing.id AND i.path = missing.path AND i.owner_type = 'Entity'
           AND i.owner_id = $3 RETURNING i.image_type",
    )
    .bind(&image_ids)
    .bind(&paths)
    .bind(entity_id)
    .fetch_all(&mut *tx)
    .await?;
    let removed = types.len() as u64;
    if owner_exists {
        finish_image_deletion(&mut tx, "Entity", entity_id, types).await?;
    }
    tx.commit().await?;
    Ok(removed)
}

/// Delete one image record after its file was observed missing at request time.
pub async fn delete_missing_file_record(
    pool: &PgPool,
    image_id: i64,
    observed_path: &str,
    owner_type: &str,
    owner_id: i64,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let owner_exists = lock_image_owner_exists(&mut tx, owner_type, owner_id).await?;
    let types: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images WHERE id = $1 AND owner_type = $2 AND owner_id = $3 AND path = $4 RETURNING image_type",
    )
    .bind(image_id)
    .bind(owner_type)
    .bind(owner_id)
    .bind(observed_path)
    .fetch_all(&mut *tx)
    .await?;
    let removed = !types.is_empty();
    if owner_exists {
        finish_image_deletion(&mut tx, owner_type, owner_id, types).await?;
    }
    tx.commit().await?;
    Ok(removed)
}

/// Prune stale artwork files for the entity owning `version_id` and return its
/// current `(image_tags, backdrop_image_tags)` JSONB columns.
pub async fn get_entity_image_tags(
    pool: &PgPool,
    version_id: i64,
) -> emby_core::error::AppResult<Option<(serde_json::Value, serde_json::Value)>> {
    let Some(entity_id) =
        sqlx::query_scalar::<_, i64>("SELECT entity_id FROM media_versions WHERE id = $1")
            .bind(version_id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    prune_missing_files_for_entity(pool, entity_id).await?;
    let values = sqlx::query_as::<_, (serde_json::Value, serde_json::Value)>(
        "SELECT image_tags, backdrop_image_tags FROM media_entities WHERE id = $1",
    )
    .bind(entity_id)
    .fetch_optional(pool)
    .await?;
    Ok(values)
}

/// Serialize all `Entity` image table mutations and denormalized `media_entities`
/// tag refreshes for the same canonical entity so concurrent image writes/deletes
/// cannot lose tags or race on `media_entities.image_tags`.
async fn lock_entity_images_advisory(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: i64,
) -> Result<(), sqlx::Error> {
    crate::repo::lock_text_advisory_tx(transaction, &format!("entity-images:{entity_id}")).await
}

/// Serialize mutations before reading indices, always locking the owner before its images.
async fn lock_image_owner_exists(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: &str,
    owner_id: i64,
) -> Result<bool, sqlx::Error> {
    let sql = match owner_type {
        "Entity" => {
            lock_entity_images_advisory(tx, owner_id).await?;
            "SELECT id FROM media_entities WHERE id = $1 FOR NO KEY UPDATE"
        }
        "Collection" => "SELECT id FROM collections WHERE id = $1 FOR NO KEY UPDATE",
        "Library" => "SELECT id FROM libraries WHERE id = $1 FOR NO KEY UPDATE",
        "Genre" => "SELECT id FROM taxonomy_items WHERE id = $1 FOR NO KEY UPDATE",
        _ => {
            crate::repo::lock_text_advisory_tx(
                tx,
                &format!("owner-images:{owner_type}:{owner_id}"),
            )
            .await?;
            return Ok(true);
        }
    };
    Ok(sqlx::query(sql)
        .bind(owner_id)
        .fetch_optional(&mut **tx)
        .await?
        .is_some())
}

async fn lock_image_owner(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: &str,
    owner_id: i64,
) -> emby_core::error::AppResult<()> {
    if !lock_image_owner_exists(tx, owner_type, owner_id).await? {
        return Err(emby_core::error::AppError::NotFound(format!(
            "{owner_type} {owner_id} not found"
        )));
    }
    Ok(())
}

async fn finish_image_deletion(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: &str,
    owner_id: i64,
    types: Vec<String>,
) -> Result<(), sqlx::Error> {
    if types.is_empty() {
        return Ok(());
    }
    // Stage dense ranks as -1, -2, ... so neither update can collide with a live index.
    sqlx::query(
        r#"WITH ranked AS (
               SELECT id, row_number() OVER (PARTITION BY image_type ORDER BY image_index) AS n
               FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = ANY($3)
           )
           UPDATE images i SET image_index = -ranked.n
           FROM ranked WHERE i.id = ranked.id AND i.image_index <> ranked.n - 1"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(&types)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE images SET image_index = -image_index - 1
         WHERE owner_type = $1 AND owner_id = $2 AND image_type = ANY($3) AND image_index < 0",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(&types)
    .execute(&mut **tx)
    .await?;
    if owner_type == "Entity" {
        sync_entity_image_tags_in_transaction(tx, owner_id).await?;
    }
    Ok(())
}

async fn sync_entity_image_tags_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    entity_id: i64,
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
    owner_ids: &[i64],
) -> emby_core::error::AppResult<Vec<(i64, String, String)>> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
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

#[derive(Debug, Clone)]
pub struct MediaVersionImageTarget {
    pub entity_id: i64,
    pub library_id: i64,
    pub item_type: String,
    pub official_rating: Option<String>,
    pub tags: serde_json::Value,
    pub image: Option<crate::models::ImageRow>,
}

#[derive(sqlx::FromRow)]
struct MediaVersionImageTargetRow {
    entity_id: i64,
    library_id: i64,
    item_type: String,
    official_rating: Option<String>,
    tags: serde_json::Value,
    #[sqlx(flatten)]
    image: JoinedImage,
}

struct JoinedImage(Option<crate::models::ImageRow>);

impl sqlx::FromRow<'_, PgRow> for JoinedImage {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        // Only a NULL primary key means the left join found no image. For a
        // match, decode each column with the same nullability as ImageRow.
        if row.try_get::<Option<i64>, _>("id")?.is_none() {
            return Ok(Self(None));
        }
        Ok(Self(Some(crate::models::ImageRow::from_row(row)?)))
    }
}

/// Return the version's access scope and item type even when it has no matching image.
pub async fn get_media_version_image_target(
    pool: &PgPool,
    version_id: i64,
    image_type: &str,
    image_index: i32,
) -> emby_core::error::AppResult<Option<MediaVersionImageTarget>> {
    let row = sqlx::query_as::<_, MediaVersionImageTargetRow>(
        r#"SELECT v.entity_id, e.library_id, e.type AS item_type,
                  COALESCE(NULLIF(btrim(e.official_rating), ''), series_e.official_rating) AS official_rating,
                  e.tags,
                  i.id AS id, i.owner_id, i.owner_type, i.image_type,
                  i.image_index, i.path, i.tag, i.width, i.height, i.size, i.format
           FROM media_versions v
           JOIN media_entities e ON e.id = v.entity_id
           LEFT JOIN media_versions series_v ON series_v.id = e.series_id
           LEFT JOIN media_entities series_e ON series_e.id = series_v.entity_id
                                            AND series_e.type = 'Series'
           LEFT JOIN images i ON i.owner_type = 'Entity'
                             AND i.owner_id = v.entity_id
                             AND i.image_type = $2
                             AND i.image_index = $3
           WHERE v.id = $1"#,
    )
    .bind(version_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| MediaVersionImageTarget {
        entity_id: row.entity_id,
        library_id: row.library_id,
        item_type: row.item_type,
        official_rating: row.official_rating,
        tags: row.tags,
        image: row.image.0,
    }))
}

/// Replace an incomplete dimension pair if the image still matches the inspected file.
pub async fn backfill_dimensions_if_missing(
    pool: &PgPool,
    image_id: i64,
    expected_tag: &str,
    expected_path: &str,
    width: i32,
    height: i32,
) -> emby_core::error::AppResult<bool> {
    if width <= 0 || height <= 0 {
        return Ok(false);
    }
    let result = sqlx::query(
        r#"UPDATE images SET width = $4, height = $5
           WHERE id = $1 AND tag = $2 AND path = $3 AND (width IS NULL OR height IS NULL)"#,
    )
    .bind(image_id)
    .bind(expected_tag)
    .bind(expected_path)
    .bind(width)
    .bind(height)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_owner_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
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
    owner_id: i64,
    image_type: &str,
    image_index: Option<i32>,
) -> emby_core::error::AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    lock_image_owner(&mut tx, owner_type, owner_id).await?;
    let paths = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3
         AND ($4::int IS NULL OR image_index = $4) RETURNING path",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_all(&mut *tx)
    .await?;
    if image_index.is_some() && !paths.is_empty() {
        finish_image_deletion(&mut tx, owner_type, owner_id, vec![image_type.to_owned()]).await?;
    } else if owner_type == "Entity" {
        sync_entity_image_tags_in_transaction(&mut tx, owner_id).await?;
    }
    tx.commit().await?;
    Ok(paths)
}

pub async fn list_owner_images_ordered(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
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

async fn move_image_index_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: &str,
    owner_id: i64,
    image_type: &str,
    from: i32,
    to: i32,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE images SET image_index = $5 WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 AND image_index = $4",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .bind(from)
    .bind(to)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

pub async fn swap_owner_image_index(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
    image_type: &str,
    index: i32,
    new_index: i32,
) -> emby_core::error::AppResult<bool> {
    if index < 0 || new_index < 0 {
        return Ok(false);
    }
    let temp_index = i32::MIN;
    let mut tx = pool.begin().await?;
    lock_image_owner(&mut tx, owner_type, owner_id).await?;
    let _: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM images WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3 ORDER BY image_index FOR UPDATE",
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(image_type)
    .fetch_all(&mut *tx)
    .await?;

    let updated =
        move_image_index_tx(&mut tx, owner_type, owner_id, image_type, index, temp_index).await?;
    if updated == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    if index != new_index {
        move_image_index_tx(&mut tx, owner_type, owner_id, image_type, new_index, index).await?;
    }
    move_image_index_tx(
        &mut tx, owner_type, owner_id, image_type, temp_index, new_index,
    )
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
    owner_ids: &[i64],
    case_insensitive: bool,
) -> emby_core::error::AppResult<Vec<(i64, String)>> {
    if owner_ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = if case_insensitive {
        r#"SELECT owner_id, tag
           FROM images
           WHERE owner_type = $1
             AND owner_id = ANY($2)
             AND image_type IN ('Primary', 'primary')
             AND image_index = 0"#
    } else {
        r#"SELECT owner_id, tag
           FROM images
           WHERE owner_type = $1
             AND image_type = 'Primary'
             AND image_index = 0
             AND owner_id = ANY($2)"#
    };
    let rows: Vec<(i64, String)> = sqlx::query_as(sql)
        .bind(owner_type)
        .bind(owner_ids)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Fetch both fallback candidates without imposing an order on cover sampling.
pub async fn get_entity_artwork_paths(
    pool: &PgPool,
    entity_ids: &[i64],
) -> emby_core::error::AppResult<std::collections::HashMap<(i64, bool), String>> {
    if entity_ids.is_empty() {
        return Ok(Default::default());
    }
    let rows = sqlx::query_as::<_, (i64, bool, String)>(
        "SELECT owner_id, image_type = 'Backdrop', path FROM images
         WHERE owner_type = 'Entity' AND owner_id = ANY($1)
           AND image_index = 0 AND image_type IN ('Primary', 'Backdrop')",
    )
    .bind(entity_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, backdrop, path)| ((id, backdrop), path))
        .collect())
}

pub async fn get_owner_image_path_and_tag(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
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

/// Passing None appends under the owner lock. Explicit indices replace only that slot.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_owner_image(
    pool: &PgPool,
    owner_type: &str,
    owner_id: i64,
    image_type: &str,
    image_index: impl Into<Option<i32>>,
    path: &str,
    tag: &str,
    width: Option<i32>,
    height: Option<i32>,
    size: impl Into<Option<i64>>,
    format: &str,
) -> emby_core::error::AppResult<i32> {
    let requested_index = image_index.into();
    if matches!(requested_index, Some(index) if index < 0) {
        return Err(emby_core::error::AppError::ValidationError(
            "Invalid image index".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_image_owner(&mut tx, owner_type, owner_id).await?;
    let index = match requested_index {
        Some(index) => index,
        None => {
            sqlx::query_scalar(
                "SELECT COALESCE(MAX(image_index) + 1, 0) FROM images
             WHERE owner_type = $1 AND owner_id = $2 AND image_type = $3",
            )
            .bind(owner_type)
            .bind(owner_id)
            .bind(image_type)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    let image = StagedImage {
        image_type: image_type.to_owned(),
        image_index: index,
        path: path.to_owned(),
        tag: tag.to_owned(),
        width,
        height,
        size: size.into(),
        format: format.to_owned(),
    };
    write_image(&mut tx, owner_type, owner_id, &image).await?;
    if owner_type == "Entity" {
        sync_entity_image_tags_in_transaction(&mut tx, owner_id).await?;
    }
    tx.commit().await?;
    Ok(index)
}

async fn write_image(
    tx: &mut Transaction<'_, Postgres>,
    owner_type: &str,
    owner_id: i64,
    image: &StagedImage,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO images (owner_type, owner_id, image_type, image_index, path, tag, width, height, size, format)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
           ON CONFLICT (owner_type, owner_id, image_type, image_index)
           DO UPDATE SET path=$5, tag=$6, width=$7, height=$8, size=$9, format=$10"#,
    )
    .bind(owner_type)
    .bind(owner_id)
    .bind(&image.image_type)
    .bind(image.image_index)
    .bind(&image.path)
    .bind(&image.tag)
    .bind(image.width)
    .bind(image.height)
    .bind(image.size)
    .bind(&image.format)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub struct StagedImage {
    pub image_type: String,
    pub image_index: i32,
    pub path: String,
    pub tag: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub size: Option<i64>,
    pub format: String,
}

/// Replace only types with successful downloads and publish their tags atomically.
pub async fn replace_entity_images(
    pool: &PgPool,
    entity_id: i64,
    images: &[StagedImage],
) -> Result<Vec<String>, sqlx::Error> {
    let types: Vec<_> = images
        .iter()
        .map(|image| image.image_type.as_str())
        .collect();
    let mut tx = pool.begin().await?;
    if !lock_image_owner_exists(&mut tx, "Entity", entity_id).await? {
        return Err(sqlx::Error::RowNotFound);
    }
    let paths = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = 'Entity' AND owner_id = $1 AND image_type = ANY($2) RETURNING path",
    )
    .bind(entity_id)
    .bind(&types)
    .fetch_all(&mut *tx)
    .await?;
    for image in images {
        write_image(&mut tx, "Entity", entity_id, image).await?;
    }
    sync_entity_image_tags_in_transaction(&mut tx, entity_id).await?;
    tx.commit().await?;
    Ok(paths)
}

// ============================================================
// Dedicated `user_images` table (UUID FK -> users(id))
// ============================================================

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserPrimaryImageRow {
    pub user_id: Uuid,
    pub tag: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

async fn lock_user_owner(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> emby_core::error::AppResult<()> {
    sqlx::query("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| emby_core::error::AppError::NotFound(format!("User {user_id} not found")))?;
    Ok(())
}

async fn compact_user_image_indices(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    image_type: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"WITH ranked AS (
               SELECT id, row_number() OVER (ORDER BY image_index) AS n
               FROM user_images WHERE user_id = $1 AND image_type = $2
           )
           UPDATE user_images i SET image_index = -ranked.n
           FROM ranked WHERE i.id = ranked.id AND i.image_index <> ranked.n - 1"#,
    )
    .bind(user_id)
    .bind(image_type)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE user_images SET image_index = -image_index - 1
         WHERE user_id = $1 AND image_type = $2 AND image_index < 0",
    )
    .bind(user_id)
    .bind(image_type)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn get_user_image(
    pool: &PgPool,
    user_id: Uuid,
    image_type: &str,
    image_index: i32,
) -> emby_core::error::AppResult<Option<crate::models::UserImageRow>> {
    let row = sqlx::query_as::<_, crate::models::UserImageRow>(
        r#"SELECT id, user_id, image_type, image_index, path, tag, width, height, size, format
           FROM user_images
           WHERE user_id = $1 AND image_type = $2 AND image_index = $3"#,
    )
    .bind(user_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_user_image_path_and_tag(
    pool: &PgPool,
    user_id: Uuid,
    image_type: &str,
    image_index: i32,
) -> emby_core::error::AppResult<Option<(String, String)>> {
    let row = sqlx::query_as::<_, (String, String)>(
        r#"SELECT path, tag FROM user_images
           WHERE user_id = $1 AND image_type = $2 AND image_index = $3"#,
    )
    .bind(user_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn list_user_primary_images(
    pool: &PgPool,
    user_ids: &[Uuid],
) -> emby_core::error::AppResult<Vec<UserPrimaryImageRow>> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<UserPrimaryImageRow> = sqlx::query_as(
        r#"SELECT user_id, tag, width, height
           FROM user_images
           WHERE user_id = ANY($1)
             AND image_type IN ('Primary', 'primary')
             AND image_index = 0"#,
    )
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_user_image(
    pool: &PgPool,
    user_id: Uuid,
    image_type: &str,
    image_index: impl Into<Option<i32>>,
    path: &str,
    tag: &str,
    width: Option<i32>,
    height: Option<i32>,
    size: impl Into<Option<i64>>,
    format: &str,
) -> emby_core::error::AppResult<i32> {
    let requested_index = image_index.into();
    if matches!(requested_index, Some(index) if index < 0) {
        return Err(emby_core::error::AppError::ValidationError(
            "Invalid image index".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_user_owner(&mut tx, user_id).await?;
    let index = match requested_index {
        Some(index) => index,
        None => {
            sqlx::query_scalar(
                "SELECT COALESCE(MAX(image_index) + 1, 0) FROM user_images
                 WHERE user_id = $1 AND image_type = $2",
            )
            .bind(user_id)
            .bind(image_type)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    sqlx::query(
        r#"INSERT INTO user_images (user_id, image_type, image_index, path, tag, width, height, size, format)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
           ON CONFLICT (user_id, image_type, image_index)
           DO UPDATE SET path=$4, tag=$5, width=$6, height=$7, size=$8, format=$9"#,
    )
    .bind(user_id)
    .bind(image_type)
    .bind(index)
    .bind(path)
    .bind(tag)
    .bind(width)
    .bind(height)
    .bind(size.into())
    .bind(format)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(index)
}

pub async fn delete_user_images(
    pool: &PgPool,
    user_id: Uuid,
    image_type: &str,
    image_index: Option<i32>,
) -> emby_core::error::AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    lock_user_owner(&mut tx, user_id).await?;
    let paths: Vec<String> = sqlx::query_scalar(
        "DELETE FROM user_images WHERE user_id = $1 AND image_type = $2
         AND ($3::int IS NULL OR image_index = $3) RETURNING path",
    )
    .bind(user_id)
    .bind(image_type)
    .bind(image_index)
    .fetch_all(&mut *tx)
    .await?;
    if image_index.is_some() && !paths.is_empty() {
        compact_user_image_indices(&mut tx, user_id, image_type).await?;
    }
    tx.commit().await?;
    Ok(paths)
}

/// List every cached artwork path currently referenced by `images`, `user_images`,
/// or `people` for periodic orphaned-cache pruning.
pub async fn list_all_referenced_paths(pool: &PgPool) -> emby_core::error::AppResult<Vec<String>> {
    let paths: Vec<String> = sqlx::query_scalar(
        r#"SELECT path FROM images
           UNION ALL
           SELECT path FROM user_images
           UNION ALL
           SELECT image_path FROM people
            WHERE image_path IS NOT NULL AND image_path <> ''"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(paths)
}

/// List every live `media_versions.id` for daily orphaned cache-directory
/// reconciliation (`cache/{subtitles,attachments,chapters,bif}/<version_id>`).
pub async fn list_all_version_ids(pool: &PgPool) -> emby_core::error::AppResult<HashSet<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM media_versions")
        .fetch_all(pool)
        .await?;
    Ok(ids.into_iter().collect())
}
