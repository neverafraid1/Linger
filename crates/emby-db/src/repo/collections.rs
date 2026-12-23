//! Repository for collections and collection_items tables.

use emby_core::error::AppResult;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::models::CollectionRow;

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> AppResult<Option<CollectionRow>> {
    let row = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked, pinyin_sort_name FROM collections WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<CollectionRow>> {
    let rows = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked, pinyin_sort_name FROM collections ORDER BY name",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

fn escape_like_substring(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

pub async fn list_filtered(
    pool: &PgPool,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> AppResult<Vec<CollectionRow>> {
    let Some(term) = search_term.map(str::trim).filter(|term| !term.is_empty()) else {
        return get_all(pool).await;
    };
    let search_pattern = escape_like_substring(term);
    let normalized_search = if enable_chinese_search {
        let normalized = emby_core::chinese::normalize_search_query(term);
        (!normalized.is_empty()).then_some(normalized)
    } else {
        None
    };
    let normalized_pattern = normalized_search.as_deref().map(escape_like_substring);
    let rows = sqlx::query_as::<_, CollectionRow>(
        r#"SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked, pinyin_sort_name
           FROM collections
           WHERE (
               (linlang_search_bigrams(name) @> linlang_search_bigrams($1)
                AND name ILIKE $2 ESCAPE '\')
               OR ($3::text IS NOT NULL
                   AND search_text <> ''
                   AND linlang_search_bigrams(search_text) @> linlang_search_bigrams($3)
                   AND search_text LIKE $4 ESCAPE '\')
           )
           ORDER BY name"#,
    )
    .bind(term)
    .bind(&search_pattern)
    .bind(normalized_search.as_deref())
    .bind(normalized_pattern.as_deref())
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn favorite_ids(
    pool: &PgPool,
    user_id: Uuid,
    collection_ids: &[Uuid],
) -> AppResult<std::collections::HashSet<Uuid>> {
    if collection_ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let ids = sqlx::query_scalar(
        "SELECT collection_id FROM user_collection_data WHERE user_id = $1 AND collection_id = ANY($2) AND is_favorite = TRUE",
    )
    .bind(user_id)
    .bind(collection_ids)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}

pub async fn set_favorite(
    pool: &PgPool,
    user_id: Uuid,
    collection_id: Uuid,
    is_favorite: bool,
) -> AppResult<()> {
    sqlx::query(
        r#"INSERT INTO user_collection_data (user_id, collection_id, is_favorite)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, collection_id)
           DO UPDATE SET is_favorite = EXCLUDED.is_favorite"#,
    )
    .bind(user_id)
    .bind(collection_id)
    .bind(is_favorite)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch only the requested collections.  Callers that merge BoxSets with an
/// explicit media-ID list preserve client order themselves, so the database
/// need not scan and return every collection first.
pub async fn get_by_ids(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<CollectionRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, CollectionRow>(
        "SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked, pinyin_sort_name FROM collections WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn insert(
    pool: &PgPool,
    name: &str,
    user_id: Option<Uuid>,
    is_locked: bool,
) -> AppResult<Uuid> {
    let (search_text, pinyin_sort_name) =
        crate::repo::search_index::collection_search_and_sort_keys(name);
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, default_name, default_is_locked, search_text, pinyin_sort_name) VALUES ($1,$2,$3,$1,$3,$4,$5) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(is_locked)
    .bind(&search_text)
    .bind(&pinyin_sort_name)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

fn ordered_unique_keys_for_items(
    item_ids: &[Uuid],
    key_map: &std::collections::HashMap<Uuid, String>,
) -> Vec<String> {
    let mut keys = Vec::with_capacity(item_ids.len());
    let mut seen = std::collections::HashSet::with_capacity(item_ids.len());
    for item_id in item_ids {
        if let Some(key) = key_map.get(item_id)
            && seen.insert(key.as_str())
        {
            keys.push(key.clone());
        }
    }
    keys
}

pub async fn insert_with_items(
    pool: &PgPool,
    name: &str,
    user_id: Option<Uuid>,
    item_ids: &[Uuid],
    is_locked: bool,
) -> AppResult<Uuid> {
    if item_ids.is_empty() {
        return insert(pool, name, user_id, is_locked).await;
    }
    let (search_text, pinyin_sort_name) =
        crate::repo::search_index::collection_search_and_sort_keys(name);
    let mut transaction = pool.begin().await?;
    // Tier 2a -> Tier 2c BEFORE Tier 3 (`collections`, `collection_items`).
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(&mut transaction, item_ids)
            .await?;
    let data_keys = ordered_unique_keys_for_items(item_ids, &key_map);

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, default_name, default_is_locked, search_text, pinyin_sort_name) VALUES ($1,$2,$3,$1,$3,$4,$5) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(is_locked)
    .bind(&search_text)
    .bind(&pinyin_sort_name)
    .fetch_one(&mut *transaction)
    .await?;
    if !data_keys.is_empty() {
        let sort_orders: Vec<i64> = (0..data_keys.len())
            .map(|index| i64::try_from(index).unwrap_or(i64::MAX))
            .collect();
        sqlx::query(
            r#"INSERT INTO collection_items (collection_id, data_key, sort_order)
               SELECT $1, data_key, sort_order
               FROM UNNEST($2::text[], $3::bigint[]) AS entries(data_key, sort_order)
               ON CONFLICT (collection_id, data_key) DO NOTHING"#,
        )
        .bind(id)
        .bind(&data_keys)
        .bind(&sort_orders)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(id)
}

/// Create or refresh a collection imported from another Emby server.
///
/// The source identity makes repeated imports idempotent even for hand-made
/// BoxSets without provider IDs. Membership is replaced transactionally so a
/// source-side removal cannot leave stale items in Linlang.
pub async fn id_by_source_identity(
    pool: &PgPool,
    source_server_id: &str,
    source_item_id: &str,
) -> AppResult<Option<Uuid>> {
    let id = sqlx::query_scalar(
        "SELECT id FROM collections WHERE source_server_id = $1 AND source_item_id = $2",
    )
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_optional(pool)
    .await?;
    Ok(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionUpsertOutcome {
    Created {
        id: Uuid,
        member_count: usize,
        deferred_count: usize,
    },
    Replaced {
        id: Uuid,
        member_count: usize,
        deferred_count: usize,
    },
    PreservedIncomplete {
        id: Uuid,
    },
}

impl CollectionUpsertOutcome {
    pub fn id(self) -> Uuid {
        match self {
            Self::Created { id, .. }
            | Self::Replaced { id, .. }
            | Self::PreservedIncomplete { id } => id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_imported(
    pool: &PgPool,
    source_server_id: &str,
    source_item_id: &str,
    name: &str,
    overview: Option<&str>,
    provider_ids: &Value,
    is_locked: bool,
    item_ids: &[Uuid],
) -> AppResult<Uuid> {
    let refs: Vec<crate::repo::user_data_key::ResolvedMediaRef> = item_ids
        .iter()
        .copied()
        .map(crate::repo::user_data_key::ResolvedMediaRef::local)
        .collect();
    let outcome = upsert_imported_with_refs(
        pool,
        source_server_id,
        source_item_id,
        name,
        overview,
        provider_ids,
        is_locked,
        &refs,
        true,
    )
    .await?;
    Ok(outcome.id())
}

/// Upserts an imported collection using [`ResolvedMediaRef`] under the strict
/// Tier 1d -> Tier 2a -> Tier 2c -> Tier 3 lock hierarchy.
///
/// When the collection already existed and either `replace_existing_members`
/// is `false` OR any member fails post-lock resolution, metadata is updated
/// while existing members are preserved.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_imported_with_refs(
    pool: &PgPool,
    source_server_id: &str,
    source_item_id: &str,
    name: &str,
    overview: Option<&str>,
    provider_ids: &Value,
    is_locked: bool,
    member_refs: &[crate::repo::user_data_key::ResolvedMediaRef],
    replace_existing_members: bool,
) -> AppResult<CollectionUpsertOutcome> {
    let (search_text, pinyin_sort_name) =
        crate::repo::search_index::collection_search_and_sort_keys(name);
    let mut transaction = pool.begin().await?;
    let resolved_keys =
        crate::repo::user_data_key::resolve_media_refs_locked(&mut transaction, member_refs)
            .await?;
    let any_missing_post_lock = resolved_keys.iter().any(Option::is_none);

    let existing_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM collections WHERE source_server_id = $1 AND source_item_id = $2 FOR UPDATE",
    )
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_optional(&mut *transaction)
    .await?;
    let existed = existing_id.is_some();

    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO collections (
               name, user_id, overview, provider_ids, is_locked,
               default_name, default_is_locked, source_server_id, source_item_id,
               search_text, pinyin_sort_name
           )
           VALUES ($1, NULL, $2, $3, $4, $1, $4, $5, $6, $7, $8)
           ON CONFLICT (source_server_id, source_item_id)
               WHERE source_server_id IS NOT NULL AND source_item_id IS NOT NULL
           DO UPDATE SET
               name = EXCLUDED.name,
               overview = EXCLUDED.overview,
               provider_ids = EXCLUDED.provider_ids,
               is_locked = EXCLUDED.is_locked,
               default_name = EXCLUDED.default_name,
               default_is_locked = EXCLUDED.default_is_locked,
               search_text = EXCLUDED.search_text,
               pinyin_sort_name = EXCLUDED.pinyin_sort_name,
               date_modified = NOW()
           RETURNING id"#,
    )
    .bind(name)
    .bind(overview)
    .bind(provider_ids)
    .bind(is_locked)
    .bind(source_server_id)
    .bind(source_item_id)
    .bind(&search_text)
    .bind(&pinyin_sort_name)
    .fetch_one(&mut *transaction)
    .await?;

    if existed && (!replace_existing_members || any_missing_post_lock) {
        transaction.commit().await?;
        return Ok(CollectionUpsertOutcome::PreservedIncomplete { id });
    }

    let mut data_keys = Vec::with_capacity(resolved_keys.len());
    let mut seen = std::collections::HashSet::with_capacity(resolved_keys.len());
    let mut deferred_count = 0usize;
    for resolved in resolved_keys.into_iter().flatten() {
        if seen.insert(resolved.data_key.clone()) {
            if resolved.is_deferred {
                deferred_count += 1;
            }
            data_keys.push(resolved.data_key);
        }
    }

    sqlx::query("DELETE FROM collection_items WHERE collection_id = $1")
        .bind(id)
        .execute(&mut *transaction)
        .await?;
    if !data_keys.is_empty() {
        let sort_orders: Vec<i64> = (0..data_keys.len())
            .map(|index| i64::try_from(index).unwrap_or(i64::MAX))
            .collect();
        sqlx::query(
            r#"INSERT INTO collection_items (collection_id, data_key, sort_order)
               SELECT $1, data_key, sort_order
               FROM UNNEST($2::text[], $3::bigint[]) AS entries(data_key, sort_order)
               ON CONFLICT (collection_id, data_key) DO NOTHING"#,
        )
        .bind(id)
        .bind(&data_keys)
        .bind(&sort_orders)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    if existed {
        Ok(CollectionUpsertOutcome::Replaced {
            id,
            member_count: data_keys.len(),
            deferred_count,
        })
    } else {
        Ok(CollectionUpsertOutcome::Created {
            id,
            member_count: data_keys.len(),
            deferred_count,
        })
    }
}

pub async fn update_remote_metadata(
    pool: &PgPool,
    id: Uuid,
    overview: Option<&str>,
    provider_ids: serde_json::Value,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE collections
           SET overview = $2, provider_ids = $3, date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(overview)
    .bind(provider_ids)
    .execute(pool)
    .await?;
    Ok(())
}

/// A refresh may finish after a manual edit. Keep other provider IDs and
/// discard results for a locked collection or an outdated TMDB binding.
pub async fn refresh_tmdb_metadata(
    pool: &PgPool,
    id: Uuid,
    tmdb_id: &str,
    name: Option<&str>,
    overview: Option<&str>,
) -> AppResult<bool> {
    let name = name.map(str::trim).filter(|v| !v.is_empty());
    let overview = overview.map(str::trim).filter(|v| !v.is_empty());
    let keys = name.map(crate::repo::search_index::collection_search_and_sort_keys);
    let result = sqlx::query(
        r#"UPDATE collections SET name = COALESCE($3, name), overview = COALESCE($4, overview),
                  search_text = COALESCE($5, search_text), pinyin_sort_name = COALESCE($6, pinyin_sort_name),
                  date_modified = NOW()
           WHERE id = $1 AND NOT is_locked AND trim(provider_ids->>'Tmdb') = $2"#,
    )
    .bind(id)
    .bind(tmdb_id)
    .bind(name)
    .bind(overview)
    .bind(keys.as_ref().map(|(s, _)| s))
    .bind(keys.as_ref().map(|(_, s)| s))
    .execute(pool)
    .await?;
    Ok(result.rows_affected() != 0)
}

pub async fn update_manual_metadata(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    overview: Option<&str>,
    update_overview: bool,
    provider_ids: Option<&serde_json::Value>,
    is_locked: Option<bool>,
) -> AppResult<()> {
    let keys = name.map(crate::repo::search_index::collection_search_and_sort_keys);
    let search_text = keys.as_ref().map(|(s, _)| s.as_str());
    let pinyin_sort_name = keys.as_ref().map(|(_, p)| p.as_str());
    sqlx::query(
        r#"UPDATE collections
           SET name = COALESCE($2, name),
               overview = CASE WHEN $4 THEN $3 ELSE overview END,
               provider_ids = COALESCE($5, provider_ids),
               is_locked = COALESCE($6, is_locked),
               search_text = COALESCE($7, search_text),
               pinyin_sort_name = COALESCE($8, pinyin_sort_name),
               date_modified = NOW()
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(name)
    .bind(overview)
    .bind(update_overview)
    .bind(provider_ids)
    .bind(is_locked)
    .bind(search_text)
    .bind(pinyin_sort_name)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn reset_metadata_to_defaults(pool: &PgPool, id: Uuid) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let reset_name: Option<String> = sqlx::query_scalar(
        r#"UPDATE collections
           SET name = default_name,
               overview = NULL,
               provider_ids = '{}'::jsonb,
               is_locked = default_is_locked,
               date_modified = NOW()
           WHERE id = $1
           RETURNING name"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(name) = reset_name {
        let (search_text, pinyin_sort_name) =
            crate::repo::search_index::collection_search_and_sort_keys(&name);
        sqlx::query("UPDATE collections SET search_text = $2, pinyin_sort_name = $3 WHERE id = $1")
            .bind(id)
            .bind(&search_text)
            .bind(&pinyin_sort_name)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Atomically delete a collection and its polymorphic `images` rows, returning
/// removed paths for post-commit file cleanup.
pub async fn delete(pool: &PgPool, id: Uuid) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    let removed_images: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = 'Collection' AND owner_id = $1 RETURNING path",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM collections WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(removed_images)
}

pub async fn get_item_ids(pool: &PgPool, collection_id: Uuid) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT resolved.primary_version_id
           FROM collection_items member
           JOIN LATERAL (
               SELECT entity.primary_version_id
                 FROM media_entities entity
                WHERE entity.user_data_key = member.data_key
                  AND entity.primary_version_id IS NOT NULL
                ORDER BY entity.date_created ASC, entity.id ASC
                LIMIT 1
           ) resolved ON TRUE
           WHERE member.collection_id = $1
           ORDER BY member.sort_order, member.added_at, member.data_key"#,
    )
    .bind(collection_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

pub async fn add_items(pool: &PgPool, collection_id: Uuid, item_ids: &[Uuid]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    // Acquire Tier 2a -> Tier 2c shared locks BEFORE Tier 3 collection lock.
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(&mut transaction, item_ids)
            .await?;
    let data_keys = ordered_unique_keys_for_items(item_ids, &key_map);
    if data_keys.is_empty() {
        transaction.commit().await?;
        return Ok(());
    }

    // Serialize additions per collection. Without this row lock, concurrent
    // requests can observe the same MAX(sort_order) and assign overlapping
    // positions, leaving later reads dependent on unspecified tie ordering.
    sqlx::query("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
        .bind(collection_id)
        .execute(&mut *transaction)
        .await?;
    let max_order: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(sort_order), -1)::bigint FROM collection_items WHERE collection_id = $1",
    )
    .bind(collection_id)
    .fetch_one(&mut *transaction)
    .await?;

    let sort_orders: Vec<i64> = (0..data_keys.len())
        .map(|index| {
            let offset = i64::try_from(index).unwrap_or(i64::MAX);
            max_order.saturating_add(1).saturating_add(offset)
        })
        .collect();
    sqlx::query(
        r#"INSERT INTO collection_items (collection_id, data_key, sort_order)
           SELECT $1, data_key, sort_order
           FROM UNNEST($2::text[], $3::bigint[]) AS entries(data_key, sort_order)
           ON CONFLICT (collection_id, data_key) DO NOTHING"#,
    )
    .bind(collection_id)
    .bind(&data_keys)
    .bind(&sort_orders)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn remove_items(pool: &PgPool, collection_id: Uuid, item_ids: &[Uuid]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    // Tier 2a -> Tier 2c shared locks prevent concurrent key migration from
    // moving a target out from under the delete.
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(&mut transaction, item_ids)
            .await?;
    let data_keys = ordered_unique_keys_for_items(item_ids, &key_map);
    if !data_keys.is_empty() {
        // Tier 3b: lock parent collection row BEFORE mutating collection_items.
        sqlx::query("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
            .bind(collection_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM collection_items WHERE collection_id = $1 AND data_key = ANY($2)")
            .bind(collection_id)
            .bind(&data_keys)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, sqlx::FromRow)]
pub struct CollectionBrowseSummary {
    pub collection_id: Uuid,
    pub visible_child_count: i64,
    pub contains_requested_item: bool,
}

#[allow(clippy::too_many_arguments)]
pub async fn get_browse_summaries(
    pool: &PgPool,
    collection_ids: &[Uuid],
    visible_library_ids: &[Uuid],
    requested_item_ids: &[Uuid],
    parental_rating_limit: Option<i32>,
    policy_tags: Option<&[String]>,
    policy_inclusive: bool,
) -> AppResult<Vec<CollectionBrowseSummary>> {
    if collection_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = crate::repo::normalize_policy_tags(policy_tags);
    let policy_filter = crate::repo::policy_filter_sql("entity", "$4", "$5", "$6");
    let rows: Vec<CollectionBrowseSummary> = sqlx::query_as(trusted_sql!(
        r#"WITH requested_keys AS (
               SELECT DISTINCT entity.user_data_key AS data_key
                 FROM media_versions version
                 JOIN media_entities entity ON entity.id = version.entity_id
                WHERE version.id = ANY($3)
           )
           SELECT collection.id AS collection_id,
                  COUNT(resolved.entity_id) AS visible_child_count,
                  COALESCE(BOOL_OR(
                      resolved.entity_id IS NOT NULL
                      AND EXISTS (
                          SELECT 1 FROM requested_keys req WHERE req.data_key = member.data_key
                      )
                  ), FALSE) AS contains_requested_item
           FROM unnest($1::uuid[]) AS collection(id)
           LEFT JOIN collection_items member ON member.collection_id = collection.id
           LEFT JOIN LATERAL (
               SELECT entity.id AS entity_id
                 FROM media_entities entity
                WHERE entity.user_data_key = member.data_key
                  AND entity.primary_version_id IS NOT NULL
                  AND entity.library_id = ANY($2)
                  AND ({policy_filter})
                ORDER BY entity.date_created ASC, entity.id ASC
                LIMIT 1
           ) resolved ON TRUE
           GROUP BY collection.id"#,
    ))
    .bind(collection_ids)
    .bind(visible_library_ids)
    .bind(requested_item_ids)
    .bind(parental_rating_limit)
    .bind(normalized_tags.as_deref())
    .bind(policy_inclusive)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Find an existing collection linked to a TMDB collection ID.
pub async fn find_by_tmdb_collection_id(
    pool: &PgPool,
    tmdb_collection_id: &str,
) -> AppResult<Option<CollectionRow>> {
    let row = sqlx::query_as::<_, CollectionRow>(
        r#"SELECT id, public_id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, default_name, default_is_locked, pinyin_sort_name
           FROM collections
           WHERE provider_ids->>'Tmdb' = $1
           ORDER BY created_at ASC
           LIMIT 1"#,
    )
    .bind(tmdb_collection_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Return the canonical primary movie version ID for each distinct movie entity
/// in `library_id` that belongs to `tmdb_collection_id`, ordered by premiere/year/name.
pub async fn list_library_movie_version_ids_by_tmdb_collection(
    pool: &PgPool,
    library_id: Uuid,
    tmdb_collection_id: &str,
) -> AppResult<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"SELECT entity.primary_version_id
           FROM media_entities entity
           WHERE entity.library_id = $1
             AND entity.type = 'Movie'
             AND entity.tmdb_collection_id = $2
             AND entity.primary_version_id IS NOT NULL
           ORDER BY entity.premiere_date NULLS LAST,
                    entity.production_year NULLS LAST,
                    entity.sort_name NULLS LAST,
                    entity.name ASC"#,
    )
    .bind(library_id)
    .bind(tmdb_collection_id)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Create a TMDB-backed collection if it doesn't exist yet, or merge new member
/// items into the existing collection. Uses a transaction-scoped advisory lock
/// keyed by TMDB collection ID so concurrent movie scrapes never duplicate a BoxSet.
/// Returns `(collection_id, created)`.
pub async fn upsert_tmdb_collection(
    pool: &PgPool,
    tmdb_collection_id: &str,
    name: &str,
    overview: Option<&str>,
    item_ids: &[Uuid],
) -> AppResult<(Uuid, bool)> {
    let mut tx = pool.begin().await?;
    // Tier 1 advisory lock -> Tier 2a/2c version/entity locks -> Tier 3 collection writes.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('linlang:tmdb_collection:' || $1))")
        .bind(tmdb_collection_id)
        .execute(&mut *tx)
        .await?;

    let data_keys = if !item_ids.is_empty() {
        let key_map =
            crate::repo::user_data_key::resolve_version_data_keys_locked(&mut tx, item_ids).await?;
        ordered_unique_keys_for_items(item_ids, &key_map)
    } else {
        Vec::new()
    };

    // Tier 3b: lock existing parent collection row FOR UPDATE before reading
    // MAX(sort_order) and inserting `collection_items` so concurrent `add_items`
    // cannot invert container -> member lock order (`40P01` deadlock).
    let existing_id: Option<Uuid> = sqlx::query_scalar(
        r#"SELECT id FROM collections
           WHERE provider_ids->>'Tmdb' = $1
           ORDER BY created_at ASC
           LIMIT 1
           FOR UPDATE"#,
    )
    .bind(tmdb_collection_id)
    .fetch_optional(&mut *tx)
    .await?;

    let (collection_id, created) = if let Some(id) = existing_id {
        (id, false)
    } else {
        let provider_ids = serde_json::json!({ "Tmdb": tmdb_collection_id });
        let (search_text, pinyin_sort_name) =
            crate::repo::search_index::collection_search_and_sort_keys(name);
        let id: Uuid = sqlx::query_scalar(
            r#"INSERT INTO collections (name, user_id, overview, provider_ids, is_locked, default_name, default_is_locked, search_text, pinyin_sort_name)
               VALUES ($1, NULL, $2, $3, FALSE, $1, FALSE, $4, $5)
               RETURNING id"#,
        )
        .bind(name)
        .bind(overview)
        .bind(&provider_ids)
        .bind(&search_text)
        .bind(&pinyin_sort_name)
        .fetch_one(&mut *tx)
        .await?;
        (id, true)
    };

    if !data_keys.is_empty() {
        let max_order: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sort_order), -1)::bigint FROM collection_items WHERE collection_id = $1",
        )
        .bind(collection_id)
        .fetch_one(&mut *tx)
        .await?;
        let sort_orders: Vec<i64> = (0..data_keys.len())
            .map(|index| {
                let offset = i64::try_from(index).unwrap_or(i64::MAX);
                max_order.saturating_add(1).saturating_add(offset)
            })
            .collect();
        sqlx::query(
            r#"INSERT INTO collection_items (collection_id, data_key, sort_order)
               SELECT $1, data_key, sort_order
               FROM UNNEST($2::text[], $3::bigint[]) AS entries(data_key, sort_order)
               ON CONFLICT (collection_id, data_key) DO NOTHING"#,
        )
        .bind(collection_id)
        .bind(&data_keys)
        .bind(&sort_orders)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok((collection_id, created))
}
