//! Repository for `playlists` and content-addressed `playlist_items` tables.

use emby_core::error::AppResult;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::{PlaylistItemRow, PlaylistRow};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VisiblePlaylistItemPageRow {
    pub entry_id: i64,
    pub item_id: i64,
    pub total_record_count: i64,
}

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<PlaylistRow>> {
    let row = sqlx::query_as::<_, PlaylistRow>(
        "SELECT id, name, user_id, media_type, created_at FROM playlists WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_user(pool: &PgPool, user_id: Uuid) -> AppResult<Vec<PlaylistRow>> {
    let rows = sqlx::query_as::<_, PlaylistRow>(
        "SELECT id, name, user_id, media_type, created_at FROM playlists WHERE user_id = $1 ORDER BY name",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn insert(
    pool: &PgPool,
    name: &str,
    user_id: Uuid,
    media_type: Option<&str>,
) -> AppResult<i64> {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO playlists (name, user_id, media_type) VALUES ($1,$2,$3) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(media_type)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

pub async fn insert_with_items(
    pool: &PgPool,
    name: &str,
    user_id: Uuid,
    media_type: Option<&str>,
    item_ids: &[i64],
) -> AppResult<(i64, i32)> {
    if item_ids.is_empty() {
        let id = insert(pool, name, user_id, media_type).await?;
        return Ok((id, 0));
    }
    let mut transaction = pool.begin().await?;
    // Strictly lock Tier 2a -> Tier 2c before Tier 3 (`playlists`, `playlist_items`),
    // preserving input order and intentional duplicates.
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(&mut transaction, item_ids)
            .await?;
    let resolved_keys: Vec<String> = item_ids
        .iter()
        .filter_map(|id| key_map.get(id).cloned())
        .collect();

    let id: i64 = sqlx::query_scalar(
        "INSERT INTO playlists (name, user_id, media_type) VALUES ($1,$2,$3) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(media_type)
    .fetch_one(&mut *transaction)
    .await?;

    let item_count = i32::try_from(resolved_keys.len()).unwrap_or(i32::MAX);
    if !resolved_keys.is_empty() {
        let entry_ids: Vec<i64> = (0..resolved_keys.len())
            .map(|index| {
                i64::try_from(index)
                    .unwrap_or(i64::MAX - 1)
                    .saturating_add(1)
            })
            .collect();
        let sort_orders: Vec<i32> = (0..resolved_keys.len())
            .map(|index| i32::try_from(index).unwrap_or(i32::MAX))
            .collect();
        sqlx::query(
            r#"INSERT INTO playlist_items (playlist_id, entry_id, data_key, sort_order)
               SELECT $1, entry_id, data_key, sort_order
               FROM UNNEST($2::bigint[], $3::text[], $4::integer[])
                    AS entries(entry_id, data_key, sort_order)"#,
        )
        .bind(id)
        .bind(&entry_ids)
        .bind(&resolved_keys)
        .bind(&sort_orders)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok((id, item_count))
}

pub async fn find_by_source_identity(
    pool: &PgPool,
    user_id: Uuid,
    source_server_id: &str,
    source_item_id: &str,
) -> AppResult<Option<i64>> {
    let id = sqlx::query_scalar(
        "SELECT id FROM playlists WHERE user_id = $1 AND source_server_id = $2 AND source_item_id = $3",
    )
    .bind(user_id)
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_optional(pool)
    .await?;
    Ok(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistUpsertOutcome {
    Created {
        id: i64,
        member_count: usize,
        deferred_count: usize,
    },
    Replaced {
        id: i64,
        member_count: usize,
        deferred_count: usize,
    },
    SkippedExisting {
        id: i64,
    },
    PreservedIncomplete {
        id: i64,
    },
}

/// Upserts an imported user playlist under the strict Tier 1d -> Tier 2a ->
/// Tier 2c -> Tier 3 lock hierarchy, preserving exact item order and
/// intentional duplicates.
///
/// When `replace_existing` is `false` and the playlist already exists for this
/// `(user_id, source_server_id, source_item_id)`, existing contents are left
/// untouched (`SkippedExisting`). When the playlist already exists and either
/// `had_unresolved_before_lock` is `true` or any member fails post-lock
/// resolution, existing contents are preserved (`PreservedIncomplete`).
#[allow(clippy::too_many_arguments)]
pub async fn upsert_imported_with_refs(
    pool: &PgPool,
    user_id: Uuid,
    source_server_id: &str,
    source_item_id: &str,
    name: &str,
    media_type: Option<&str>,
    member_refs: &[crate::repo::user_data_key::ResolvedMediaRef],
    replace_existing: bool,
    had_unresolved_before_lock: bool,
) -> AppResult<PlaylistUpsertOutcome> {
    let mut transaction = pool.begin().await?;
    let resolved_keys =
        crate::repo::user_data_key::resolve_media_refs_locked(&mut transaction, member_refs)
            .await?;
    let any_missing_post_lock = resolved_keys.iter().any(Option::is_none);

    let existing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM playlists WHERE user_id = $1 AND source_server_id = $2 AND source_item_id = $3 FOR UPDATE",
    )
    .bind(user_id)
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_optional(&mut *transaction)
    .await?;

    if let Some(id) = existing_id {
        if !replace_existing {
            transaction.commit().await?;
            return Ok(PlaylistUpsertOutcome::SkippedExisting { id });
        }
        if had_unresolved_before_lock || any_missing_post_lock {
            transaction.commit().await?;
            return Ok(PlaylistUpsertOutcome::PreservedIncomplete { id });
        }
    }

    let existed = existing_id.is_some();
    let mut deferred_count = 0usize;
    let ordered_keys: Vec<String> = resolved_keys
        .into_iter()
        .flatten()
        .map(|resolved| {
            if resolved.is_deferred {
                deferred_count += 1;
            }
            resolved.data_key
        })
        .collect();

    let id: i64 = sqlx::query_scalar(
        r#"INSERT INTO playlists (name, user_id, media_type, source_server_id, source_item_id)
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT (user_id, source_server_id, source_item_id)
               WHERE source_server_id IS NOT NULL AND source_item_id IS NOT NULL
           DO UPDATE SET
               name = EXCLUDED.name,
               media_type = EXCLUDED.media_type
           RETURNING id"#,
    )
    .bind(name)
    .bind(user_id)
    .bind(media_type)
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_one(&mut *transaction)
    .await?;

    sqlx::query("DELETE FROM playlist_items WHERE playlist_id = $1")
        .bind(id)
        .execute(&mut *transaction)
        .await?;

    if !ordered_keys.is_empty() {
        let entry_ids: Vec<i64> = (0..ordered_keys.len())
            .map(|index| {
                i64::try_from(index)
                    .unwrap_or(i64::MAX - 1)
                    .saturating_add(1)
            })
            .collect();
        let sort_orders: Vec<i32> = (0..ordered_keys.len())
            .map(|index| i32::try_from(index).unwrap_or(i32::MAX))
            .collect();
        sqlx::query(
            r#"INSERT INTO playlist_items (playlist_id, entry_id, data_key, sort_order)
               SELECT $1, entry_id, data_key, sort_order
               FROM UNNEST($2::bigint[], $3::text[], $4::integer[])
                    AS entries(entry_id, data_key, sort_order)"#,
        )
        .bind(id)
        .bind(&entry_ids)
        .bind(&ordered_keys)
        .bind(&sort_orders)
        .execute(&mut *transaction)
        .await?;
    }

    transaction.commit().await?;
    if existed {
        Ok(PlaylistUpsertOutcome::Replaced {
            id,
            member_count: ordered_keys.len(),
            deferred_count,
        })
    } else {
        Ok(PlaylistUpsertOutcome::Created {
            id,
            member_count: ordered_keys.len(),
            deferred_count,
        })
    }
}

pub async fn delete(pool: &PgPool, id: i64) -> AppResult<()> {
    sqlx::query("DELETE FROM playlists WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_items(pool: &PgPool, playlist_id: i64) -> AppResult<Vec<PlaylistItemRow>> {
    let rows = sqlx::query_as::<_, PlaylistItemRow>(
        r#"SELECT entry.playlist_id,
                  entry.entry_id,
                  entry.data_key,
                  resolved.primary_version_id AS item_id,
                  entry.sort_order
           FROM playlist_items entry
           LEFT JOIN LATERAL (
               SELECT entity.primary_version_id
                 FROM media_entities entity
                WHERE entity.user_data_key = entry.data_key
                  AND entity.primary_version_id IS NOT NULL
                ORDER BY entity.date_created ASC, entity.id ASC
                LIMIT 1
           ) resolved ON TRUE
           WHERE entry.playlist_id = $1
           ORDER BY entry.sort_order, entry.entry_id"#,
    )
    .bind(playlist_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Return one visible playlist page with the total after library, parental-rating,
/// and tag visibility policies have been applied. Building DTOs for every
/// playlist entry before pagination is prohibitively expensive for large user
/// playlists.
#[allow(clippy::too_many_arguments)]
pub async fn get_visible_items_page(
    pool: &PgPool,
    playlist_id: i64,
    visible_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
    start_index: i64,
    limit: i64,
) -> AppResult<Vec<VisiblePlaylistItemPageRow>> {
    if visible_library_ids.is_empty() || limit <= 0 {
        return Ok(Vec::new());
    }
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql(
        "entity",
        "$5",
        "$6",
        "$7",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let rows = sqlx::query_as::<_, VisiblePlaylistItemPageRow>(trusted_sql!(
        r#"SELECT entry.entry_id,
                  resolved.primary_version_id AS item_id,
                  COUNT(*) OVER () AS total_record_count
           FROM playlist_items entry
           JOIN LATERAL (
               SELECT entity.primary_version_id
                 FROM media_entities entity
                WHERE entity.user_data_key = entry.data_key
                  AND entity.primary_version_id IS NOT NULL
                  AND entity.library_id = ANY($2)
                  AND {policy_filter}
                ORDER BY entity.date_created ASC, entity.id ASC
                LIMIT 1
           ) resolved ON TRUE
           WHERE entry.playlist_id = $1
           ORDER BY entry.sort_order, entry.entry_id
           OFFSET $3
           LIMIT $4"#,
    ))
    .bind(playlist_id)
    .bind(visible_library_ids)
    .bind(start_index.max(0))
    .bind(limit)
    .bind(parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy_inclusive)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_visible_item_count(
    pool: &PgPool,
    playlist_id: i64,
    visible_library_ids: &[i64],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<i64> {
    if visible_library_ids.is_empty() {
        return Ok(0);
    }
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql(
        "entity",
        "$3",
        "$4",
        "$5",
        normalized_tags.is_some(),
        policy_inclusive,
    );
    let count = sqlx::query_scalar(trusted_sql!(
        r#"SELECT COUNT(*)
           FROM playlist_items entry
           WHERE entry.playlist_id = $1
             AND EXISTS (
                 SELECT 1
                   FROM media_entities entity
                  WHERE entity.user_data_key = entry.data_key
                    AND entity.primary_version_id IS NOT NULL
                    AND entity.library_id = ANY($2)
                    AND {policy_filter}
             )"#,
    ))
    .bind(playlist_id)
    .bind(visible_library_ids)
    .bind(parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy_inclusive)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

pub async fn add_items(pool: &PgPool, playlist_id: i64, item_ids: &[i64]) -> AppResult<i32> {
    if item_ids.is_empty() {
        return Ok(0);
    }
    let mut transaction = pool.begin().await?;
    // Acquire Tier 2a -> Tier 2c shared locks BEFORE locking the playlist row (Tier 3).
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(&mut transaction, item_ids)
            .await?;
    let resolved_keys: Vec<String> = item_ids
        .iter()
        .filter_map(|id| key_map.get(id).cloned())
        .collect();
    if resolved_keys.is_empty() {
        transaction.commit().await?;
        return Ok(0);
    }

    // Serialize additions per playlist so concurrent requests cannot assign
    // the same per-playlist entry id.
    sqlx::query("SELECT id FROM playlists WHERE id = $1 FOR UPDATE")
        .bind(playlist_id)
        .execute(&mut *transaction)
        .await?;
    let max_order: i32 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(sort_order), -1) FROM playlist_items WHERE playlist_id = $1",
    )
    .bind(playlist_id)
    .fetch_one(&mut *transaction)
    .await?;
    let max_entry_id: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(entry_id), 0) FROM playlist_items WHERE playlist_id = $1",
    )
    .bind(playlist_id)
    .fetch_one(&mut *transaction)
    .await?;

    let entry_ids: Vec<i64> = (0..resolved_keys.len())
        .map(|index| {
            let offset = i64::try_from(index).unwrap_or(i64::MAX - 1);
            max_entry_id.saturating_add(1).saturating_add(offset)
        })
        .collect();
    let sort_orders: Vec<i32> = (0..resolved_keys.len())
        .map(|index| {
            let offset = i32::try_from(index).unwrap_or(i32::MAX);
            max_order.saturating_add(1).saturating_add(offset)
        })
        .collect();
    sqlx::query(
        r#"INSERT INTO playlist_items (playlist_id, entry_id, data_key, sort_order)
           SELECT $1, entry_id, data_key, sort_order
           FROM UNNEST($2::bigint[], $3::text[], $4::integer[])
                AS entries(entry_id, data_key, sort_order)"#,
    )
    .bind(playlist_id)
    .bind(&entry_ids)
    .bind(&resolved_keys)
    .bind(&sort_orders)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(i32::try_from(resolved_keys.len()).unwrap_or(i32::MAX))
}

pub async fn remove_entries(pool: &PgPool, playlist_id: i64, entry_ids: &[i64]) -> AppResult<()> {
    if entry_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    // Tier 3c: lock parent playlist row BEFORE deleting playlist_items.
    sqlx::query("SELECT id FROM playlists WHERE id = $1 FOR UPDATE")
        .bind(playlist_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM playlist_items WHERE playlist_id = $1 AND entry_id = ANY($2)")
        .bind(playlist_id)
        .bind(entry_ids)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Reorder playlist entries by providing their numeric PlaylistItemIds.
pub async fn reorder_entries(
    pool: &PgPool,
    playlist_id: i64,
    ordered_entry_ids: &[i64],
) -> AppResult<()> {
    if ordered_entry_ids.is_empty() {
        return Ok(());
    }
    let sort_orders: Vec<i32> = (0..ordered_entry_ids.len())
        .map(|index| i32::try_from(index).unwrap_or(i32::MAX))
        .collect();
    let mut tx = pool.begin().await?;
    // Tier 3c: lock parent playlist row BEFORE updating playlist_items.
    sqlx::query("SELECT id FROM playlists WHERE id = $1 FOR UPDATE")
        .bind(playlist_id)
        .execute(&mut *tx)
        .await?;
    // Repeated entry IDs were historically processed in order; DISTINCT ON
    // keeps the final position from that sequence while still issuing one
    // update statement.
    sqlx::query(
        r#"WITH ordered AS (
               SELECT entry_id, sort_order, ordinal
               FROM UNNEST($2::bigint[], $3::integer[]) WITH ORDINALITY
                    AS entries(entry_id, sort_order, ordinal)
           ), final_positions AS (
               SELECT DISTINCT ON (entry_id) entry_id, sort_order
               FROM ordered
               ORDER BY entry_id, ordinal DESC
           )
           UPDATE playlist_items item
           SET sort_order = final_positions.sort_order
           FROM final_positions
           WHERE item.playlist_id = $1
             AND item.entry_id = final_positions.entry_id"#,
    )
    .bind(playlist_id)
    .bind(ordered_entry_ids)
    .bind(&sort_orders)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
