//! Repository for collections and collection_items tables.

use emby_core::error::{AppError, AppResult};
use serde_json::Value;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::models::CollectionRow;
use crate::repo::items::{PagedResult, SortKey, SortSpec};
use crate::repo::{
    VisibilityPolicy, can_use_bigram_index, chinese_search_terms, escape_like_substring,
    normalize_policy_tags, patterns_from_terms, policy_filter_sql,
};

const COLLECTION_SELECT: &str = "id, name, user_id, created_at, overview, provider_ids, is_locked, date_modified, pinyin_sort_name";

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<CollectionRow>> {
    let row = sqlx::query_as::<_, CollectionRow>(trusted_sql!(
        "SELECT {COLLECTION_SELECT} FROM collections WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<CollectionRow>> {
    let rows = sqlx::query_as::<_, CollectionRow>(trusted_sql!(
        "SELECT {COLLECTION_SELECT} FROM collections ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn exists_any(pool: &PgPool) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections)")
        .fetch_one(pool)
        .await?;
    Ok(exists)
}

/// Fast existence check for whether a user has at least one visible collection
/// (used to decide whether the top-level `"合集"` view should be shown).
pub async fn has_any_visible_collection(
    pool: &PgPool,
    viewer_user_id: Uuid,
    is_admin: bool,
    visible_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<bool> {
    if is_admin {
        return exists_any(pool).await;
    }
    if visible_library_ids.is_empty() {
        return Ok(false);
    }
    let mut qb = QueryBuilder::<Postgres>::new("");
    let visibility = push_collection_policy(&mut qb, policy);
    qb.push(
        "SELECT EXISTS (
                SELECT 1
                FROM collections c
                JOIN collection_items member ON member.collection_id = c.id
                JOIN media_entities entity ON entity.user_data_key = member.data_key
                CROSS JOIN policy
                WHERE (c.user_id IS NULL OR c.user_id = ",
    )
    .push_bind(viewer_user_id)
    .push(
        ")
                  AND entity.primary_version_id IS NOT NULL
                  AND entity.library_id = ANY(",
    )
    .push_bind(visible_library_ids.to_vec())
    .push(") AND (")
    .push(visibility)
    .push("))");
    let has_any: bool = qb.build_query_scalar().fetch_one(pool).await?;
    Ok(has_any)
}

pub async fn list_filtered(
    pool: &PgPool,
    search_term: Option<&str>,
    enable_chinese_search: bool,
) -> AppResult<Vec<CollectionRow>> {
    let Some(term) = search_term.map(str::trim).filter(|term| !term.is_empty()) else {
        return get_all(pool).await;
    };
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        "SELECT {COLLECTION_SELECT} FROM collections c WHERE "
    ));
    push_search_predicate(&mut qb, term, enable_chinese_search);
    qb.push(" ORDER BY name");
    Ok(qb.build_query_as::<CollectionRow>().fetch_all(pool).await?)
}

fn push_search_predicate(qb: &mut QueryBuilder<Postgres>, term: &str, chinese: bool) {
    let terms = chinese_search_terms(term, chinese);
    // Collections suppress the raw branch if either spelling matches.
    let lower = term.to_lowercase();
    let include_raw = !terms.iter().flatten().any(|value| value == &lower);
    let raw = include_raw.then(|| term.to_owned());
    let patterns: Vec<_> = patterns_from_terms(terms, raw, escape_like_substring).collect();
    let use_bigram_index = can_use_bigram_index(&patterns);
    qb.push("(c.search_text <> '' AND (");
    for (index, search) in patterns.into_iter().enumerate() {
        if index > 0 {
            qb.push(" OR ");
        }
        qb.push("(");
        if use_bigram_index {
            qb.push("linlang_search_bigrams(c.search_text) @> linlang_search_bigrams(")
                .push_bind(search.term)
                .push(") AND ");
        }
        qb.push(if search.raw {
            "c.name ILIKE "
        } else {
            "c.search_text LIKE "
        })
        .push_bind(search.pattern)
        .push(" ESCAPE E'\\\\')");
    }
    qb.push("))");
}

pub async fn favorite_ids(
    pool: &PgPool,
    user_id: Uuid,
    collection_ids: &[i64],
) -> AppResult<std::collections::HashSet<i64>> {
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
    collection_id: i64,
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
pub async fn get_by_ids(pool: &PgPool, ids: &[i64]) -> AppResult<Vec<CollectionRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, CollectionRow>(trusted_sql!(
        "SELECT {COLLECTION_SELECT} FROM collections WHERE id = ANY($1)"
    ))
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
) -> AppResult<i64> {
    let mut conn = pool.acquire().await?;
    insert_on(&mut conn, name, user_id, is_locked).await
}

pub(crate) async fn insert_on(
    pool: &mut sqlx::PgConnection,
    name: &str,
    user_id: Option<Uuid>,
    is_locked: bool,
) -> AppResult<i64> {
    let (search_text, pinyin_sort_name) =
        crate::repo::search_index::collection_search_and_sort_keys(name);
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, search_text, pinyin_sort_name) VALUES ($1,$2,$3,$4,$5) RETURNING id",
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

pub(crate) async fn resolve_ordered_unique_keys_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    item_ids: &[i64],
) -> AppResult<Vec<String>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let key_map =
        crate::repo::user_data_key::resolve_version_data_keys_locked(tx, item_ids).await?;
    let mut keys = Vec::with_capacity(item_ids.len());
    let mut seen = std::collections::HashSet::with_capacity(item_ids.len());
    for item_id in item_ids {
        if let Some(key) = key_map.get(item_id)
            && seen.insert(key.as_str())
        {
            keys.push(key.clone());
        }
    }
    Ok(keys)
}

pub async fn insert_with_items(
    pool: &PgPool,
    name: &str,
    user_id: Option<Uuid>,
    item_ids: &[i64],
    is_locked: bool,
) -> AppResult<i64> {
    if item_ids.is_empty() {
        return insert(pool, name, user_id, is_locked).await;
    }
    let (search_text, pinyin_sort_name) =
        crate::repo::search_index::collection_search_and_sort_keys(name);
    let mut transaction = pool.begin().await?;
    // Tier 2a -> Tier 2c BEFORE Tier 3 (`collections`, `collection_items`).
    let data_keys = resolve_ordered_unique_keys_tx(&mut transaction, item_ids).await?;

    let id: i64 = sqlx::query_scalar(
        "INSERT INTO collections (name, user_id, is_locked, search_text, pinyin_sort_name) VALUES ($1,$2,$3,$4,$5) RETURNING id",
    )
    .bind(name)
    .bind(user_id)
    .bind(is_locked)
    .bind(&search_text)
    .bind(&pinyin_sort_name)
    .fetch_one(&mut *transaction)
    .await?;
    append_locked_items(&mut transaction, id, &data_keys).await?;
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
) -> AppResult<Option<i64>> {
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
        id: i64,
        member_count: usize,
        deferred_count: usize,
    },
    Replaced {
        id: i64,
        member_count: usize,
        deferred_count: usize,
    },
    PreservedIncomplete {
        id: i64,
    },
    PreservedManaged {
        id: i64,
    },
}

impl CollectionUpsertOutcome {
    pub fn id(self) -> i64 {
        match self {
            Self::Created { id, .. }
            | Self::Replaced { id, .. }
            | Self::PreservedIncomplete { id }
            | Self::PreservedManaged { id } => id,
        }
    }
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

    let existing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM collections WHERE source_server_id = $1 AND source_item_id = $2 FOR UPDATE",
    )
    .bind(source_server_id)
    .bind(source_item_id)
    .fetch_optional(&mut *transaction)
    .await?;
    let existed = existing_id.is_some();
    if let Some(id) = existing_id
        && is_collection_managed_tx(&mut transaction, id).await?
    {
        transaction.commit().await?;
        return Ok(CollectionUpsertOutcome::PreservedManaged { id });
    }

    let id: i64 = sqlx::query_scalar(
        r#"INSERT INTO collections (
               name, user_id, overview, provider_ids, is_locked,
               source_server_id, source_item_id,
               search_text, pinyin_sort_name
           )
           VALUES ($1, NULL, $2, $3, $4, $5, $6, $7, $8)
           ON CONFLICT (source_server_id, source_item_id)
               WHERE source_server_id IS NOT NULL AND source_item_id IS NOT NULL
           DO UPDATE SET
               name = EXCLUDED.name,
               overview = EXCLUDED.overview,
               provider_ids = EXCLUDED.provider_ids,
               is_locked = EXCLUDED.is_locked,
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
    // The metadata upsert above also touches date_modified for an empty replacement.
    append_locked_items(&mut transaction, id, &data_keys).await?;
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

/// A refresh may finish after a manual edit. Keep other provider IDs and
/// discard results for a locked collection or an outdated TMDB binding.
pub async fn refresh_tmdb_metadata(
    pool: &PgPool,
    id: i64,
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

/// Call after locking the collection so adoption and ordinary writes serialize.
pub(crate) async fn is_collection_managed_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    collection_id: i64,
) -> AppResult<bool> {
    let managed: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM smart_collections WHERE collection_id = $1)
               OR EXISTS (SELECT 1 FROM external_lists WHERE target_collection_id = $1)"#,
    )
    .bind(collection_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(managed)
}

/// Lock an existing collection row `FOR UPDATE` inside `tx` and verify it is a
/// global (non-private) collection not yet managed by `smart_collections` or
/// `external_lists`.
pub async fn lock_adoptable_global_collection_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    collection_id: i64,
) -> AppResult<CollectionRow> {
    let existing_col = sqlx::query_as::<_, CollectionRow>(trusted_sql!(
        "SELECT {COLLECTION_SELECT} FROM collections WHERE id = $1 FOR UPDATE"
    ))
    .bind(collection_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Collection {collection_id} not found")))?;
    if existing_col.user_id.is_some() {
        return Err(AppError::ValidationError(
            "仅支持接管全局共享合集，不支持接管个人私有合集".into(),
        ));
    }
    if is_collection_managed_tx(tx, collection_id).await? {
        return Err(AppError::ValidationError(
            "该合集已绑定智能编排规则或外部榜单".into(),
        ));
    }
    Ok(existing_col)
}

pub(crate) async fn update_manual_metadata_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    id: i64,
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
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn update_manual_metadata(
    pool: &PgPool,
    id: i64,
    name: Option<&str>,
    overview: Option<&str>,
    update_overview: bool,
    provider_ids: Option<&serde_json::Value>,
    is_locked: Option<bool>,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    update_manual_metadata_tx(
        &mut tx,
        id,
        name,
        overview,
        update_overview,
        provider_ids,
        is_locked,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeleteCollectionOutcome {
    Deleted(Vec<String>),
    Managed,
    NotFound,
}

/// Serialize ordinary deletion with both kinds of adoption. The separate
/// statement after FOR UPDATE sees any binding committed while we waited.
pub async fn delete_if_unmanaged(pool: &PgPool, id: i64) -> AppResult<DeleteCollectionOutcome> {
    let mut tx = pool.begin().await?;
    let locked =
        sqlx::query_scalar::<_, i64>("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let outcome = if locked.is_none() {
        DeleteCollectionOutcome::NotFound
    } else if is_collection_managed_tx(&mut tx, id).await? {
        DeleteCollectionOutcome::Managed
    } else {
        DeleteCollectionOutcome::Deleted(delete_tx(&mut tx, id).await?)
    };
    tx.commit().await?;
    Ok(outcome)
}

/// Unconditional removal for curation-owned targets and rollback.
pub async fn delete(pool: &PgPool, id: i64) -> AppResult<Vec<String>> {
    let mut tx = pool.begin().await?;
    let removed_images = delete_tx(&mut tx, id).await?;
    tx.commit().await?;
    Ok(removed_images)
}

pub(crate) async fn delete_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    id: i64,
) -> AppResult<Vec<String>> {
    let removed_images: Vec<String> = sqlx::query_scalar(
        "DELETE FROM images WHERE owner_type = 'Collection' AND owner_id = $1 RETURNING path",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM collections WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(removed_images)
}

#[derive(Debug, Clone, Default)]
pub struct PublicCollectionSampleScope<'a> {
    pub allowed_library_ids: Option<&'a [i64]>,
    pub max_parental_rating: Option<i32>,
    pub exclude_unrated: bool,
    pub blocked_tags: &'a [String],
    pub inclusive_tag_allowlists: &'a [Vec<String>],
}

fn push_public_sample_entity_predicates(
    qb: &mut QueryBuilder<Postgres>,
    scope: &PublicCollectionSampleScope<'_>,
) {
    qb.push(" AND entity.primary_version_id IS NOT NULL");
    if let Some(lib_ids) = scope.allowed_library_ids {
        qb.push(" AND entity.library_id = ANY(")
            .push_bind(lib_ids.to_vec())
            .push(")");
    }
    if let Some(limit) = scope.max_parental_rating {
        qb.push(" AND (")
            .push(crate::repo::items::inherited_parental_rating_value_sql(
                "entity",
            ))
            .push(") <= ")
            .push_bind(limit);
    }
    if scope.exclude_unrated {
        qb.push(" AND (")
            .push(crate::repo::items::inherited_official_rating_sql("entity"))
            .push(") IS NOT NULL");
    }
    if let Some(blocked) = normalize_policy_tags(Some(scope.blocked_tags)) {
        qb.push(" AND NOT (linlang_normalized_text_array(entity.tags) ?| ")
            .push_bind(blocked)
            .push(")");
    }
    for allow_list in scope.inclusive_tag_allowlists {
        if let Some(normalized_allow) = normalize_policy_tags(Some(allow_list.as_slice())) {
            qb.push(
                " AND jsonb_typeof(entity.tags) = 'array' AND entity.tags <> '[]'::jsonb \
                 AND linlang_normalized_text_array(entity.tags) ?| ",
            )
            .push_bind(normalized_allow);
        } else {
            qb.push(" AND FALSE");
        }
    }
}

/// Fetch ordered member `primary_version_id` lists for up to `max_collections`
/// non-empty public global collections (`user_id IS NULL`) whose members satisfy
/// `scope`, skipping empty or out-of-scope collections before applying `LIMIT`.
pub async fn list_non_empty_public_collection_item_ids(
    pool: &PgPool,
    scope: &PublicCollectionSampleScope<'_>,
    max_collections: usize,
) -> AppResult<Vec<(i64, Vec<i64>)>> {
    if max_collections == 0
        || scope.allowed_library_ids.is_some_and(|ids| ids.is_empty())
        || scope.max_parental_rating.is_some_and(|limit| limit < 0)
        || scope
            .inclusive_tag_allowlists
            .iter()
            .any(|allow_list| normalize_policy_tags(Some(allow_list.as_slice())).is_none())
    {
        return Ok(Vec::new());
    }

    let limit = i64::try_from(max_collections).unwrap_or(i64::MAX);
    let mut qb = QueryBuilder::<Postgres>::new(
        "WITH sampled_collections AS (
            SELECT c.id, c.name
              FROM collections c
             WHERE c.user_id IS NULL
               AND EXISTS (
                   SELECT 1
                     FROM collection_items member
                     JOIN media_entities entity ON entity.user_data_key = member.data_key
                    WHERE member.collection_id = c.id",
    );
    push_public_sample_entity_predicates(&mut qb, scope);
    qb.push(
        "      )
             ORDER BY c.name ASC, c.id ASC
             LIMIT ",
    )
    .push_bind(limit)
    .push(
        ")
        SELECT sc.id AS collection_id, resolved.primary_version_id
          FROM sampled_collections sc
          JOIN collection_items member ON member.collection_id = sc.id
          JOIN LATERAL (
              SELECT entity.primary_version_id
                FROM media_entities entity
               WHERE entity.user_data_key = member.data_key",
    );
    push_public_sample_entity_predicates(&mut qb, scope);
    qb.push(
        "      ORDER BY entity.date_created ASC, entity.id ASC
               LIMIT 1
          ) resolved ON TRUE
         ORDER BY sc.name ASC, sc.id ASC, member.sort_order ASC, member.added_at ASC, member.data_key ASC",
    );

    let rows: Vec<(i64, i64)> = qb.build_query_as().fetch_all(pool).await?;
    let mut grouped: Vec<(i64, Vec<i64>)> = Vec::new();
    for (collection_id, version_id) in rows {
        if let Some((last_id, items)) = grouped.last_mut()
            && *last_id == collection_id
        {
            items.push(version_id);
        } else {
            grouped.push((collection_id, vec![version_id]));
        }
    }
    Ok(grouped)
}

pub async fn get_item_ids(pool: &PgPool, collection_id: i64) -> AppResult<Vec<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar(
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

/// The parent must already be locked or newly inserted. Keep duplicate adds
/// idempotent, including the modification timestamp used by BoxSet ETags.
async fn append_locked_items(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    collection_id: i64,
    data_keys: &[String],
) -> AppResult<()> {
    if data_keys.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"WITH added AS (
               INSERT INTO collection_items (collection_id, data_key, sort_order)
               SELECT $1, entry.data_key,
                      (SELECT COALESCE(MAX(sort_order), -1) FROM collection_items
                       WHERE collection_id = $1) + entry.ordinality
               FROM unnest($2::text[]) WITH ORDINALITY AS entry(data_key, ordinality)
               ON CONFLICT (collection_id, data_key) DO NOTHING
               RETURNING 1
           )
           UPDATE collections SET date_modified = NOW()
           WHERE id = $1 AND date_modified IS DISTINCT FROM NOW()
             AND EXISTS (SELECT 1 FROM added)"#,
    )
    .bind(collection_id)
    .bind(data_keys)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn add_items(pool: &PgPool, collection_id: i64, item_ids: &[i64]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    // Acquire Tier 2a -> Tier 2c shared locks BEFORE Tier 3 collection lock.
    let data_keys = resolve_ordered_unique_keys_tx(&mut transaction, item_ids).await?;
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
    append_locked_items(&mut transaction, collection_id, &data_keys).await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn remove_items(pool: &PgPool, collection_id: i64, item_ids: &[i64]) -> AppResult<()> {
    if item_ids.is_empty() {
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    // Tier 2a -> Tier 2c shared locks prevent concurrent key migration from
    // moving a target out from under the delete.
    let data_keys = resolve_ordered_unique_keys_tx(&mut transaction, item_ids).await?;
    if !data_keys.is_empty() {
        // Tier 3b: lock parent collection row BEFORE mutating collection_items.
        sqlx::query("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
            .bind(collection_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            r#"WITH removed AS (
                   DELETE FROM collection_items WHERE collection_id = $1 AND data_key = ANY($2)
                   RETURNING 1
               )
               UPDATE collections SET date_modified = NOW()
               WHERE id = $1 AND EXISTS (SELECT 1 FROM removed)"#,
        )
        .bind(collection_id)
        .bind(&data_keys)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(())
}

pub(crate) async fn replace_locked_collection_items_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    collection_id: i64,
    data_keys: &[String],
) -> AppResult<()> {
    sqlx::query("DELETE FROM collection_items WHERE collection_id = $1")
        .bind(collection_id)
        .execute(&mut **tx)
        .await?;

    if !data_keys.is_empty() {
        sqlx::query(
            r#"INSERT INTO collection_items (collection_id, data_key, sort_order)
               SELECT $1, entry.data_key, (entry.ordinality - 1)::integer
                 FROM unnest($2::text[]) WITH ORDINALITY AS entry(data_key, ordinality)
               ON CONFLICT (collection_id, data_key) DO NOTHING"#,
        )
        .bind(collection_id)
        .bind(data_keys)
        .execute(&mut **tx)
        .await?;
    }

    sqlx::query("UPDATE collections SET date_modified = NOW() WHERE id = $1")
        .bind(collection_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Atomically replace all members of a collection with `item_ids` in exact
/// order (deduplicating by resolved `user_data_key`), updating
/// `collections.date_modified` and returning the number of inserted entries.
pub async fn replace_items_ordered(
    pool: &PgPool,
    collection_id: i64,
    item_ids: &[i64],
) -> AppResult<usize> {
    let mut transaction = pool.begin().await?;
    let Some(count) = replace_items_ordered_tx(&mut transaction, collection_id, item_ids).await?
    else {
        transaction.rollback().await?;
        return Ok(0);
    };
    transaction.commit().await?;
    Ok(count)
}

pub(crate) async fn replace_items_ordered_tx(
    transaction: &mut sqlx::Transaction<'_, Postgres>,
    collection_id: i64,
    item_ids: &[i64],
) -> AppResult<Option<usize>> {
    // Acquire Tier 2a -> Tier 2c shared locks BEFORE Tier 3b collection lock.
    let data_keys = resolve_ordered_unique_keys_tx(transaction, item_ids).await?;

    let exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
            .bind(collection_id)
            .fetch_optional(&mut **transaction)
            .await?;
    if exists.is_none() {
        return Ok(None);
    }

    replace_locked_collection_items_tx(transaction, collection_id, &data_keys).await?;
    Ok(Some(data_keys.len()))
}

pub struct CollectionBrowseQuery<'a> {
    pub viewer_user_id: Uuid,
    pub is_admin: bool,
    pub visible_library_ids: &'a [i64],
    pub policy: VisibilityPolicy<'a>,
    pub collection_ids: &'a [i64],
    pub requested_item_ids: &'a [i64],
    pub exclude_tokens: &'a [String],
    pub include_user_data: bool,
    pub is_favorite: Option<bool>,
    pub search_term: Option<&'a str>,
    pub enable_chinese_search: bool,
    pub enable_pinyin_sort: bool,
    pub name_starts_with: Option<&'a str>,
    pub name_starts_with_or_greater: Option<&'a str>,
    pub name_less_than: Option<&'a str>,
    pub sort_by: Option<&'a str>,
    pub sort_order: Option<&'a str>,
    pub start_index: i64,
    pub limit: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub struct CollectionBrowseRow {
    #[sqlx(flatten)]
    pub collection: CollectionRow,
    pub is_favorite: bool,
    pub visible_child_count: i64,
}

fn browse_order(q: &CollectionBrowseQuery<'_>) -> String {
    if q.sort_by.is_none() && q.sort_order.is_none() && !q.enable_pinyin_sort {
        return "p.name, p.id".into();
    }
    let spec = SortSpec::parse(q.sort_by, q.sort_order);
    let mut terms = Vec::new();
    let mut has_sort_key = false;
    for clause in spec.clauses {
        let column = match clause.key {
            SortKey::DateCreated | SortKey::DateLastContentAdded => "p.created_at",
            SortKey::DateModified => "p.date_modified",
            SortKey::IsFavoriteOrLiked => "p.is_favorite",
            _ => {
                has_sort_key = true;
                "p.sort_key"
            }
        };
        terms.push(format!("{column} {}", clause.direction.sql()));
    }
    if !has_sort_key {
        terms.push(format!("p.sort_key {}", spec.primary_direction.sql()));
    }
    terms.push("p.name, p.id".into());
    terms.join(", ")
}

// A data key counts once even when several visible entities resolve to it.
// Inline this relation so both the eligibility test and page-only count can
// use the collection_items index without materializing every member.
fn push_collection_policy(qb: &mut QueryBuilder<Postgres>, policy: VisibilityPolicy<'_>) -> String {
    let tags = normalize_policy_tags(policy.blocked_tags);
    let visibility = policy_filter_sql(
        "entity",
        "policy.rating",
        "policy.tags",
        "policy.inclusive",
        tags.is_some(),
        policy.tag_blocking_mode_inclusive,
    );
    qb.push("WITH policy AS (SELECT ")
        .push_bind(policy.parental_rating_limit)
        .push("::integer AS rating, ")
        .push_bind(tags)
        .push("::text[] AS tags, ")
        .push_bind(policy.tag_blocking_mode_inclusive)
        .push("::boolean AS inclusive)");
    visibility
}

fn push_visible_members(
    qb: &mut QueryBuilder<Postgres>,
    q: &CollectionBrowseQuery<'_>,
    effective_library_ids: &[i64],
    scoped_entity_ids: Option<&[i64]>,
) {
    let visibility = push_collection_policy(qb, q.policy);
    qb.push(
        ", visible_members AS NOT MATERIALIZED (
            SELECT member.collection_id, member.data_key FROM collection_items member
            WHERE EXISTS (
                SELECT 1 FROM media_entities entity CROSS JOIN policy
                WHERE entity.user_data_key = member.data_key
                  AND entity.primary_version_id IS NOT NULL
                  AND entity.library_id = ANY(",
    )
    .push_bind(effective_library_ids.to_vec())
    .push(") AND (")
    .push(visibility)
    .push(")");
    if let Some(entity_ids) = scoped_entity_ids {
        qb.push(" AND entity.id = ANY(")
            .push_bind(entity_ids.to_vec())
            .push(")");
    }
    qb.push(")), ");
}

fn push_collection_filters(
    qb: &mut QueryBuilder<Postgres>,
    q: &CollectionBrowseQuery<'_>,
    require_visible_member: bool,
) {
    if !q.is_admin {
        qb.push(" AND (c.user_id IS NULL OR c.user_id = ")
            .push_bind(q.viewer_user_id)
            .push(")");
    }
    if !q.collection_ids.is_empty() {
        qb.push(" AND c.id = ANY(")
            .push_bind(q.collection_ids.to_vec())
            .push(")");
    }
    if !q.exclude_tokens.is_empty() {
        qb.push(" AND c.id::text <> ALL(")
            .push_bind(q.exclude_tokens.to_vec())
            .push(")");
    }
    if let Some(favorite) = q.is_favorite {
        qb.push(" AND COALESCE(ud.is_favorite, FALSE) = ")
            .push_bind(favorite);
    }
    if let Some(term) = q.search_term.map(str::trim).filter(|v| !v.is_empty()) {
        qb.push(" AND ");
        push_search_predicate(qb, term, q.enable_chinese_search);
    }
    if require_visible_member {
        qb.push(" AND EXISTS (SELECT 1 FROM visible_members vm WHERE vm.collection_id = c.id");
        if !q.requested_item_ids.is_empty() {
            qb.push(
                " AND vm.data_key IN (
                    SELECT entity.user_data_key FROM media_versions version
                    JOIN media_entities entity ON entity.id = version.entity_id
                    WHERE version.id = ANY(",
            )
            .push_bind(q.requested_item_ids.to_vec())
            .push("))");
        }
        qb.push(")");
    }
}

fn push_name_filters(qb: &mut QueryBuilder<Postgres>, q: &CollectionBrowseQuery<'_>) {
    for (value, operator) in [
        (q.name_starts_with, "^@"),
        (q.name_starts_with_or_greater, ">="),
        (q.name_less_than, "<"),
    ] {
        if let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) {
            qb.push(" AND sort_key ")
                .push(operator)
                .push(" ")
                .push_bind(value.to_lowercase());
        }
    }
}

/// Keep count, visibility, sort and page in one snapshot. Fetch the collection
/// metadata and count visible children only after the page has been selected.
pub async fn browse_page(
    pool: &PgPool,
    q: &CollectionBrowseQuery<'_>,
) -> AppResult<PagedResult<CollectionBrowseRow>> {
    browse_page_in_scope(pool, q, None, None).await
}

/// Like [`browse_page`], optionally scoping collections to those that contain at
/// least one visible member item belonging to `scope_library_ids` (intersected
/// with `q.visible_library_ids`) and/or `scoped_entity_ids`. When either scope
/// filter is `Some(...)`, even administrators see only collections that have at
/// least one member in scope.
pub async fn browse_page_in_scope(
    pool: &PgPool,
    q: &CollectionBrowseQuery<'_>,
    scope_library_ids: Option<&[i64]>,
    scoped_entity_ids: Option<&[i64]>,
) -> AppResult<PagedResult<CollectionBrowseRow>> {
    if scoped_entity_ids.is_some_and(|ids| ids.is_empty()) {
        return Ok(PagedResult {
            items: Vec::new(),
            total_count: 0,
        });
    }
    let require_visible_member = scope_library_ids.is_some()
        || scoped_entity_ids.is_some()
        || !q.is_admin
        || !q.requested_item_ids.is_empty();
    let effective_library_ids: Vec<i64> = match scope_library_ids {
        Some(scope_ids) => scope_ids
            .iter()
            .copied()
            .filter(|id| q.visible_library_ids.contains(id))
            .collect(),
        None => q.visible_library_ids.to_vec(),
    };
    if require_visible_member && effective_library_ids.is_empty() {
        return Ok(PagedResult {
            items: Vec::new(),
            total_count: 0,
        });
    }

    let mut qb = QueryBuilder::<Postgres>::new("");
    push_visible_members(&mut qb, q, &effective_library_ids, scoped_entity_ids);
    qb.push(
        "candidates AS (
            SELECT c.id, c.name, c.created_at, c.date_modified,
                   COALESCE(ud.is_favorite, FALSE) AS is_favorite, ",
    );
    if q.enable_pinyin_sort {
        qb.push("COALESCE(NULLIF(c.pinyin_sort_name, ''), lower(c.name))");
    } else {
        qb.push("lower(c.name)");
    }
    let favorite_user =
        (q.include_user_data || q.is_favorite.is_some()).then_some(q.viewer_user_id);
    qb.push(
        r#" COLLATE "C" AS sort_key FROM collections c
        LEFT JOIN user_collection_data ud ON ud.collection_id = c.id AND ud.user_id = "#,
    )
    .push_bind(favorite_user)
    .push(" WHERE TRUE");
    push_collection_filters(&mut qb, q, require_visible_member);
    qb.push("), matches AS (SELECT * FROM candidates WHERE TRUE");
    push_name_filters(&mut qb, q);
    let order = browse_order(q);
    qb.push("), page AS (SELECT * FROM matches p ORDER BY ")
        .push(&order)
        .push(" LIMIT ")
        .push_bind(q.limit.map(|n| n.max(0)))
        .push(" OFFSET ")
        .push_bind(q.start_index.max(0))
        .push(
            ")
            SELECT totals.total_count, c.id, c.name, c.user_id, c.created_at, c.overview,
                   c.provider_ids, c.is_locked, c.date_modified, c.pinyin_sort_name,
                   p.is_favorite,
                   (SELECT COUNT(*) FROM visible_members vm WHERE vm.collection_id = p.id)
                       AS visible_child_count
            FROM (SELECT COUNT(*) AS total_count FROM matches) totals
            LEFT JOIN page p ON TRUE
            LEFT JOIN collections c ON c.id = p.id
            ORDER BY ",
        )
        .push(order);
    let rows = qb.build().fetch_all(pool).await?;
    let mut items = Vec::with_capacity(rows.len());
    let mut total_count = 0;
    for row in rows {
        total_count = row.try_get("total_count")?;
        if row.try_get::<Option<i64>, _>("id")?.is_some() {
            items.push(CollectionBrowseRow::from_row(&row)?);
        }
    }
    Ok(PagedResult { items, total_count })
}

/// Find an existing collection linked to a TMDB collection ID.
pub async fn find_by_tmdb_collection_id(
    pool: &PgPool,
    tmdb_collection_id: &str,
) -> AppResult<Option<CollectionRow>> {
    let row = sqlx::query_as::<_, CollectionRow>(trusted_sql!(
        r#"SELECT {COLLECTION_SELECT}
           FROM collections
           WHERE provider_ids->>'Tmdb' = $1
           ORDER BY created_at ASC
           LIMIT 1"#
    ))
    .bind(tmdb_collection_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Return the canonical primary movie version ID for each distinct movie entity
/// in `library_id` that belongs to `tmdb_collection_id`, ordered by premiere/year/name.
pub async fn list_library_movie_version_ids_by_tmdb_collection(
    pool: &PgPool,
    library_id: i64,
    tmdb_collection_id: &str,
) -> AppResult<Vec<i64>> {
    let ids: Vec<i64> = sqlx::query_scalar(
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
    item_ids: &[i64],
) -> AppResult<(i64, bool)> {
    let mut tx = pool.begin().await?;
    // Tier 1 advisory lock -> Tier 2a/2c version/entity locks -> Tier 3 collection writes.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('linlang:tmdb_collection:' || $1))")
        .bind(tmdb_collection_id)
        .execute(&mut *tx)
        .await?;

    let data_keys = resolve_ordered_unique_keys_tx(&mut tx, item_ids).await?;

    // Tier 3b: lock existing parent collection row FOR UPDATE before reading
    // MAX(sort_order) and inserting `collection_items` so concurrent `add_items`
    // cannot invert container -> member lock order (`40P01` deadlock).
    let existing_id: Option<i64> = sqlx::query_scalar(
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
        let id: i64 = sqlx::query_scalar(
            r#"INSERT INTO collections (name, user_id, overview, provider_ids, is_locked, search_text, pinyin_sort_name)
               VALUES ($1, NULL, $2, $3, FALSE, $4, $5)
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

    append_locked_items(&mut tx, collection_id, &data_keys).await?;
    tx.commit().await?;
    Ok((collection_id, created))
}
