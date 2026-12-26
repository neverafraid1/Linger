//! Repository for `external_lists` and `external_list_items` tables.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use serde_json::Value as JsonValue;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder};

use crate::models::{ExternalListItemRow, ExternalListRow};
use crate::repo::{
    VisibilityPolicy, normalize_policy_tags, push_normalized_tag_filter,
    push_parental_rating_filter,
};

const LIST_SELECT_COLS: &str = "id, name, provider, source_url, source_list_id, output_mode, \
    target_library_id, target_collection_id, show_missing_items, collection_type, \
    source_library_ids, pinned_item_ids, max_items, auto_refresh_hours, enabled, \
    last_synced_at, last_sync_status, last_error, total_entries, matched_entries, \
    created_at, updated_at";

const ITEM_SELECT_COLS: &str = "id, list_id, position, media_type, title, original_title, \
    production_year, overview, community_rating, tmdb_id, imdb_id, poster_url, \
    backdrop_url, genres, updated_at";

const INSERT_CHUNK_SIZE: usize = 200;

#[derive(Debug, Clone)]
pub struct NewExternalList<'a> {
    pub name: &'a str,
    pub provider: &'a str,
    pub source_url: &'a str,
    pub source_list_id: &'a str,
    pub output_mode: &'a str,
    pub target_library_id: Option<i64>,
    pub target_collection_id: Option<i64>,
    pub show_missing_items: bool,
    pub collection_type: &'a str,
    pub source_library_ids: &'a [i64],
    pub pinned_item_ids: &'a [i64],
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct UpdateExternalList<'a> {
    pub name: &'a str,
    pub provider: &'a str,
    pub source_url: &'a str,
    pub source_list_id: &'a str,
    pub output_mode: &'a str,
    pub show_missing_items: bool,
    pub collection_type: &'a str,
    pub source_library_ids: &'a [i64],
    pub pinned_item_ids: &'a [i64],
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpsertExternalListItem {
    pub position: i32,
    pub media_type: String,
    pub title: String,
    pub original_title: Option<String>,
    pub production_year: Option<i32>,
    pub overview: Option<String>,
    pub community_rating: Option<f32>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub genres: JsonValue,
}

#[derive(Debug, Clone, FromRow)]
struct ExistingItemSnapshot {
    id: i64,
    media_type: String,
    tmdb_id: Option<String>,
    imdb_id: Option<String>,
    overview: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    genres: JsonValue,
}

#[derive(Debug, Clone)]
struct PreparedListItem {
    preserved_id: Option<i64>,
    position: i32,
    media_type: String,
    title: String,
    original_title: Option<String>,
    production_year: Option<i32>,
    overview: Option<String>,
    community_rating: Option<f32>,
    tmdb_id: Option<String>,
    imdb_id: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    genres: JsonValue,
}

#[derive(Debug, FromRow)]
pub struct ExternalListAccess {
    pub output_mode: String,
    pub target_library_id: Option<i64>,
    pub target_collection_id: Option<i64>,
    pub show_missing_items: bool,
    pub source_library_ids: Vec<i64>,
}

#[derive(FromRow)]
struct JoinedExternalListItemRow {
    #[sqlx(flatten)]
    item: ExternalListItemRow,
    #[sqlx(flatten)]
    access: ExternalListAccess,
}

pub async fn get_all(pool: &PgPool) -> AppResult<Vec<ExternalListRow>> {
    let rows = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        "SELECT {LIST_SELECT_COLS} FROM external_lists ORDER BY created_at ASC, id ASC"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_by_id(pool: &PgPool, id: i64) -> AppResult<Option<ExternalListRow>> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        "SELECT {LIST_SELECT_COLS} FROM external_lists WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_target_library_id(
    pool: &PgPool,
    library_id: i64,
) -> AppResult<Option<ExternalListRow>> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        "SELECT {LIST_SELECT_COLS} FROM external_lists WHERE target_library_id = $1 ORDER BY id ASC LIMIT 1"
    ))
    .bind(library_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_by_target_collection_id(
    pool: &PgPool,
    collection_id: i64,
) -> AppResult<Option<ExternalListRow>> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        "SELECT {LIST_SELECT_COLS} FROM external_lists WHERE target_collection_id = $1 ORDER BY id ASC LIMIT 1"
    ))
    .bind(collection_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn insert(pool: &PgPool, input: &NewExternalList<'_>) -> AppResult<ExternalListRow> {
    let mut conn = pool.acquire().await?;
    insert_on(&mut conn, input).await
}

/// Bind the list at insertion so a concurrent adoption cannot observe a partial target.
pub async fn insert_with_collection(
    pool: &PgPool,
    input: &NewExternalList<'_>,
    adopt_id: Option<i64>,
    overview: Option<&str>,
    update_overview: bool,
) -> AppResult<(ExternalListRow, i64)> {
    use super::collections;
    let mut tx = pool.begin().await?;
    let id = if let Some(id) = adopt_id {
        collections::lock_adoptable_global_collection_tx(&mut tx, id).await?;
        id
    } else {
        collections::insert_on(&mut tx, input.name, None, false).await?
    };
    if adopt_id.is_some() || update_overview {
        collections::update_manual_metadata_tx(
            &mut tx,
            id,
            Some(input.name),
            overview,
            update_overview,
            None,
            None,
        )
        .await?;
    }
    let mut bound = input.clone();
    bound.target_library_id = None;
    bound.target_collection_id = Some(id);
    let row = insert_on(&mut tx, &bound).await?;
    tx.commit().await?;
    Ok((row, id))
}

async fn insert_on(
    pool: &mut sqlx::PgConnection,
    input: &NewExternalList<'_>,
) -> AppResult<ExternalListRow> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        r#"INSERT INTO external_lists (
               name, provider, source_url, source_list_id, output_mode,
               target_library_id, target_collection_id, show_missing_items,
               collection_type, source_library_ids, pinned_item_ids,
               max_items, auto_refresh_hours, enabled
           )
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
           RETURNING {LIST_SELECT_COLS}"#
    ))
    .bind(input.name)
    .bind(input.provider)
    .bind(input.source_url)
    .bind(input.source_list_id)
    .bind(input.output_mode)
    .bind(input.target_library_id)
    .bind(input.target_collection_id)
    .bind(input.show_missing_items)
    .bind(input.collection_type)
    .bind(input.source_library_ids)
    .bind(input.pinned_item_ids)
    .bind(input.max_items)
    .bind(input.auto_refresh_hours)
    .bind(input.enabled)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Atomically updates an `external_lists` row and, when `source_changed` is
/// `true`, resets sync metadata (`last_synced_at = NULL`, `last_sync_status =
/// 'pending'`, `last_error = NULL`, `total_entries = 0`, `matched_entries = 0`)
/// and clears stale `external_list_items` in the same transaction.
pub async fn update_and_reset_if_source_changed(
    pool: &PgPool,
    id: i64,
    input: &UpdateExternalList<'_>,
    source_changed: bool,
) -> AppResult<Option<ExternalListRow>> {
    if !source_changed {
        let mut connection = pool.acquire().await?;
        return update_on(&mut connection, id, input, "").await;
    }
    let mut tx = pool.begin().await?;
    let reset = "last_synced_at = NULL, last_sync_status = 'pending', last_error = NULL,
                 total_entries = 0, matched_entries = 0,";
    let row = update_on(&mut tx, id, input, reset).await?;
    if row.is_some() {
        sqlx::query("DELETE FROM external_list_items WHERE list_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(row)
}

async fn update_on(
    conn: &mut sqlx::PgConnection,
    id: i64,
    input: &UpdateExternalList<'_>,
    reset: &'static str,
) -> AppResult<Option<ExternalListRow>> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        r#"UPDATE external_lists
              SET name = $2,
                  provider = $3,
                  source_url = $4,
                  source_list_id = $5,
                  output_mode = $6,
                  show_missing_items = $7,
                  collection_type = $8,
                  source_library_ids = $9,
                  pinned_item_ids = $10,
                  max_items = $11,
                  auto_refresh_hours = $12,
                  enabled = $13,
                  {reset}
                  updated_at = NOW()
            WHERE id = $1
        RETURNING {LIST_SELECT_COLS}"#
    ))
    .bind(id)
    .bind(input.name)
    .bind(input.provider)
    .bind(input.source_url)
    .bind(input.source_list_id)
    .bind(input.output_mode)
    .bind(input.show_missing_items)
    .bind(input.collection_type)
    .bind(input.source_library_ids)
    .bind(input.pinned_item_ids)
    .bind(input.max_items)
    .bind(input.auto_refresh_hours)
    .bind(input.enabled)
    .fetch_optional(conn)
    .await?;
    Ok(row)
}

pub async fn set_targets(
    pool: &PgPool,
    id: i64,
    target_library_id: Option<i64>,
    target_collection_id: Option<i64>,
) -> AppResult<ExternalListRow> {
    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        r#"UPDATE external_lists
              SET target_library_id = $2,
                  target_collection_id = $3,
                  updated_at = NOW()
            WHERE id = $1
        RETURNING {LIST_SELECT_COLS}"#
    ))
    .bind(id)
    .bind(target_library_id)
    .bind(target_collection_id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

pub async fn update_name_by_target_library_id(
    pool: &PgPool,
    library_id: i64,
    name: &str,
) -> AppResult<u64> {
    let result = sqlx::query(
        r#"UPDATE external_lists
              SET name = $2,
                  updated_at = NOW()
            WHERE target_library_id = $1"#,
    )
    .bind(library_id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub struct DeletedExternalList {
    pub target_library_id: Option<i64>,
    pub removed_collection_id: Option<i64>,
    pub removed_collection_images: Vec<String>,
}

pub async fn delete(pool: &PgPool, id: i64) -> AppResult<bool> {
    let result = sqlx::query("DELETE FROM external_lists WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Atomically delete an external list and, when `delete_target` is true, its
/// owned target collection under a single `FOR UPDATE` transaction so no
/// concurrent re-adoption can slip between unbinding and collection deletion.
pub async fn delete_with_collection_target(
    pool: &PgPool,
    id: i64,
    delete_target: bool,
) -> AppResult<Option<DeletedExternalList>> {
    let mut tx = pool.begin().await?;
    let Some((target_library_id, target_collection_id)) = sqlx::query_as::<
        _,
        (Option<i64>, Option<i64>),
    >(
        "SELECT target_library_id, target_collection_id FROM external_lists WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(None);
    };

    let locked_collection = if delete_target && let Some(col_id) = target_collection_id {
        sqlx::query_scalar::<_, i64>("SELECT id FROM collections WHERE id = $1 FOR UPDATE")
            .bind(col_id)
            .fetch_optional(&mut *tx)
            .await?
    } else {
        None
    };

    sqlx::query("DELETE FROM external_lists WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;

    let mut removed_collection_id = None;
    let mut removed_collection_images = Vec::new();
    if let Some(col_id) = locked_collection
        && !crate::repo::collections::is_collection_managed_tx(&mut tx, col_id).await?
    {
        removed_collection_images = crate::repo::collections::delete_tx(&mut tx, col_id).await?;
        removed_collection_id = Some(col_id);
    }

    tx.commit().await?;
    Ok(Some(DeletedExternalList {
        target_library_id,
        removed_collection_id,
        removed_collection_images,
    }))
}

fn non_empty_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn has_non_empty_json_array(value: &JsonValue) -> bool {
    value.as_array().is_some_and(|arr| !arr.is_empty())
}

fn prepare_replacement_items(
    existing: &[ExistingItemSnapshot],
    incoming: &[UpsertExternalListItem],
) -> Vec<PreparedListItem> {
    let mut by_tmdb: HashMap<(&str, &str), usize> = HashMap::with_capacity(existing.len());
    let mut by_imdb: HashMap<(&str, String), usize> = HashMap::with_capacity(existing.len());

    for (idx, row) in existing.iter().enumerate() {
        if let Some(tmdb) = row
            .tmdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_tmdb
                .entry((row.media_type.as_str(), tmdb))
                .or_insert(idx);
        }
        if let Some(imdb) = row
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            by_imdb
                .entry((row.media_type.as_str(), imdb.to_ascii_lowercase()))
                .or_insert(idx);
        }
    }

    let mut used_ids: HashSet<i64> = HashSet::with_capacity(existing.len());
    let mut prepared = Vec::with_capacity(incoming.len());

    for item in incoming {
        let matched = item
            .tmdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|tmdb| by_tmdb.get(&(item.media_type.as_str(), tmdb)).copied())
            .filter(|&idx| !used_ids.contains(&existing[idx].id))
            .or_else(|| {
                item.imdb_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|imdb| {
                        by_imdb
                            .get(&(item.media_type.as_str(), imdb.to_ascii_lowercase()))
                            .copied()
                    })
                    .filter(|&idx| !used_ids.contains(&existing[idx].id))
            })
            .map(|idx| &existing[idx]);

        let preserved_id = matched.map(|row| {
            used_ids.insert(row.id);
            row.id
        });
        let overview = non_empty_opt(item.overview.as_deref())
            .or_else(|| matched.and_then(|row| non_empty_opt(row.overview.as_deref())));
        let poster_url = non_empty_opt(item.poster_url.as_deref())
            .or_else(|| matched.and_then(|row| non_empty_opt(row.poster_url.as_deref())));
        let backdrop_url = non_empty_opt(item.backdrop_url.as_deref())
            .or_else(|| matched.and_then(|row| non_empty_opt(row.backdrop_url.as_deref())));
        let genres = if has_non_empty_json_array(&item.genres) {
            item.genres.clone()
        } else if let Some(row) = matched.filter(|row| has_non_empty_json_array(&row.genres)) {
            row.genres.clone()
        } else if item.genres.is_array() {
            item.genres.clone()
        } else {
            serde_json::json!([])
        };

        prepared.push(PreparedListItem {
            preserved_id,
            position: item.position,
            media_type: item.media_type.clone(),
            title: item.title.clone(),
            original_title: non_empty_opt(item.original_title.as_deref()),
            production_year: item.production_year,
            overview,
            community_rating: item.community_rating,
            tmdb_id: non_empty_opt(item.tmdb_id.as_deref()),
            imdb_id: non_empty_opt(item.imdb_id.as_deref()),
            poster_url,
            backdrop_url,
            genres,
        });
    }

    prepared
}

/// Atomically replace all entries of an external list while preserving stable
/// `external_list_items.id` values and previously enriched metadata fields for
/// matching `(media_type, tmdb_id)` or `(media_type, imdb_id)` entries.
pub async fn replace_items(
    pool: &PgPool,
    list_id: i64,
    items: &[UpsertExternalListItem],
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let list_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM external_lists WHERE id = $1 FOR UPDATE")
            .bind(list_id)
            .fetch_optional(&mut *tx)
            .await?;
    if list_exists.is_none() {
        tx.rollback().await?;
        return Ok(());
    }

    let existing = sqlx::query_as::<_, ExistingItemSnapshot>(
        r#"SELECT id, media_type, tmdb_id, imdb_id, overview, poster_url, backdrop_url, genres
             FROM external_list_items
            WHERE list_id = $1
            ORDER BY position ASC, id ASC
              FOR UPDATE"#,
    )
    .bind(list_id)
    .fetch_all(&mut *tx)
    .await?;

    let prepared = prepare_replacement_items(&existing, items);

    sqlx::query("DELETE FROM external_list_items WHERE list_id = $1")
        .bind(list_id)
        .execute(&mut *tx)
        .await?;

    for chunk in prepared.chunks(INSERT_CHUNK_SIZE) {
        let mut qb = QueryBuilder::<Postgres>::new(
            "INSERT INTO external_list_items (\
             id, list_id, position, media_type, title, original_title, \
             production_year, overview, community_rating, tmdb_id, imdb_id, \
             poster_url, backdrop_url, genres, updated_at) ",
        );
        qb.push_values(chunk, |mut row, entry| {
            if let Some(existing_id) = entry.preserved_id {
                row.push_bind(existing_id);
            } else {
                row.push("nextval('public.emby_public_media_id_seq'::regclass)");
            }
            row.push_bind(list_id)
                .push_bind(entry.position)
                .push_bind(&entry.media_type)
                .push_bind(&entry.title)
                .push_bind(&entry.original_title)
                .push_bind(entry.production_year)
                .push_bind(&entry.overview)
                .push_bind(entry.community_rating)
                .push_bind(&entry.tmdb_id)
                .push_bind(&entry.imdb_id)
                .push_bind(&entry.poster_url)
                .push_bind(&entry.backdrop_url)
                .push_bind(&entry.genres)
                .push("NOW()");
        });
        qb.build().execute(&mut *tx).await?;
    }

    tx.commit().await?;
    Ok(())
}

pub async fn update_sync_status(
    pool: &PgPool,
    id: i64,
    status: &str,
    last_error: Option<&str>,
    total_entries: i32,
    matched_entries: i32,
    synced_at: Option<DateTime<Utc>>,
) -> AppResult<ExternalListRow> {
    let (row, _) = complete_sync_and_replace_collection(
        pool,
        id,
        status,
        last_error,
        total_entries,
        matched_entries,
        synced_at,
        None,
    )
    .await?;
    Ok(row)
}

/// Atomically replace target `collection_items` (when provided) and update
/// `external_lists` sync metadata (`last_synced_at`, counts, status) in one
/// transaction so a failed status write never leaves an adopted collection
/// wiped with `last_synced_at IS NULL`.
#[allow(clippy::too_many_arguments)]
pub async fn complete_sync_and_replace_collection(
    pool: &PgPool,
    id: i64,
    status: &str,
    last_error: Option<&str>,
    total_entries: i32,
    matched_entries: i32,
    synced_at: Option<DateTime<Utc>>,
    target_collection_items: Option<(i64, &[i64])>,
) -> AppResult<(ExternalListRow, Option<usize>)> {
    let mut tx = pool.begin().await?;
    let synced_count = if let Some((collection_id, ordered_ids)) = target_collection_items {
        Some(
            crate::repo::collections::replace_items_ordered_tx(&mut tx, collection_id, ordered_ids)
                .await?
                .unwrap_or(0),
        )
    } else {
        None
    };

    let row = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        r#"UPDATE external_lists
              SET last_sync_status = $2,
                  last_error = $3,
                  total_entries = $4,
                  matched_entries = $5,
                  last_synced_at = COALESCE($6, last_synced_at),
                  updated_at = NOW()
            WHERE id = $1
        RETURNING {LIST_SELECT_COLS}"#
    ))
    .bind(id)
    .bind(status)
    .bind(last_error)
    .bind(total_entries)
    .bind(matched_entries)
    .bind(synced_at)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok((row, synced_count))
}

pub async fn list_items(pool: &PgPool, list_id: i64) -> AppResult<Vec<ExternalListItemRow>> {
    let rows = sqlx::query_as::<_, ExternalListItemRow>(trusted_sql!(
        "SELECT {ITEM_SELECT_COLS} FROM external_list_items WHERE list_id = $1 ORDER BY position ASC, id ASC"
    ))
    .bind(list_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_item_by_id(
    pool: &PgPool,
    item_id: i64,
) -> AppResult<Option<(ExternalListItemRow, ExternalListAccess)>> {
    let row = sqlx::query_as::<_, JoinedExternalListItemRow>(
        r#"SELECT eli.*, el.output_mode, el.target_library_id, el.target_collection_id,
                  el.show_missing_items, el.source_library_ids
             FROM external_list_items eli
             JOIN external_lists el ON el.id = eli.list_id
            WHERE eli.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| (row.item, row.access)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalMatchTarget {
    pub entity_id: i64,
    pub version_id: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct ExternalListItemStub {
    pub id: i64,
    pub position: i32,
    pub media_type: String,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
}

pub async fn list_item_stubs(pool: &PgPool, list_id: i64) -> AppResult<Vec<ExternalListItemStub>> {
    let rows = sqlx::query_as::<_, ExternalListItemStub>(
        r#"SELECT id, position, media_type, tmdb_id, imdb_id
             FROM external_list_items
            WHERE list_id = $1
            ORDER BY position ASC, id ASC"#,
    )
    .bind(list_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedMatchTarget {
    pub entity_id: i64,
    pub version_id: i64,
    pub media_type: String,
}

/// Filter `pinned_ids` to locally visible `(entity_id, version_id, media_type)`
/// targets inside `allowed_library_ids` matching `collection_type` and `policy`,
/// preserving the original `pinned_ids` order without hydrating wide JSONB rows.
pub async fn filter_visible_pinned_targets(
    pool: &PgPool,
    pinned_ids: &[i64],
    allowed_library_ids: &[i64],
    collection_type: &str,
    policy: VisibilityPolicy<'_>,
) -> AppResult<Vec<PinnedMatchTarget>> {
    if pinned_ids.is_empty() || allowed_library_ids.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"SELECT v.id AS version_id, e.id AS entity_id, e.type AS media_type
             FROM media_versions v
             JOIN media_entities e ON e.id = v.entity_id
            WHERE v.id = ANY("#,
    );
    qb.push_bind(pinned_ids.to_vec());
    qb.push(") AND e.library_id = ANY(")
        .push_bind(allowed_library_ids.to_vec())
        .push(")");
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => {
            qb.push(" AND e.type = 'Movie'");
        }
        "tvshows" => {
            qb.push(" AND e.type = 'Series'");
        }
        _ => {}
    }
    push_parental_rating_filter(&mut qb, "e", policy.parental_rating_limit);
    push_normalized_tag_filter(
        &mut qb,
        "e",
        normalized_tags,
        policy.tag_blocking_mode_inclusive,
    );
    let rows: Vec<(i64, i64, String)> = qb.build_query_as().fetch_all(pool).await?;
    let mut by_version: HashMap<i64, (i64, String)> = rows
        .into_iter()
        .map(|(version_id, entity_id, media_type)| (version_id, (entity_id, media_type)))
        .collect();
    let mut out = Vec::with_capacity(by_version.len());
    for &version_id in pinned_ids {
        if let Some((entity_id, media_type)) = by_version.remove(&version_id) {
            out.push(PinnedMatchTarget {
                entity_id,
                version_id,
                media_type,
            });
        }
    }
    Ok(out)
}

fn normalized_non_empty_lower(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

async fn query_indexed_provider_targets(
    pool: &PgPool,
    provider_lower: &str,
    external_ids_lower: &[String],
    allowed_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<(String, String), LocalMatchTarget>> {
    if external_ids_lower.is_empty() || allowed_library_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"SELECT p.media_type,
                  LOWER(p.external_id) AS external_id,
                  e.id AS entity_id,
                  e.primary_version_id AS version_id
             FROM media_entity_provider_ids p
             JOIN media_entities e
               ON e.id = p.entity_id
              AND e.library_id = ANY("#,
    );
    qb.push_bind(allowed_library_ids.to_vec());
    qb.push(
        r#")
              AND e.primary_version_id IS NOT NULL
              AND e.type = p.media_type
            WHERE LOWER(p.provider) = "#,
    );
    qb.push_bind(provider_lower);
    qb.push(" AND LOWER(p.external_id) = ANY(")
        .push_bind(external_ids_lower.to_vec())
        .push(") AND p.library_id = ANY(")
        .push_bind(allowed_library_ids.to_vec())
        .push(")");
    push_parental_rating_filter(&mut qb, "e", policy.parental_rating_limit);
    push_normalized_tag_filter(
        &mut qb,
        "e",
        normalized_tags,
        policy.tag_blocking_mode_inclusive,
    );
    qb.push(" ORDER BY e.primary_version_id ASC");

    let rows: Vec<(String, String, i64, i64)> = qb.build_query_as().fetch_all(pool).await?;
    let mut out = HashMap::with_capacity(rows.len());
    for (media_type, external_id, entity_id, version_id) in rows {
        out.entry((media_type, external_id))
            .or_insert(LocalMatchTarget {
                entity_id,
                version_id,
            });
    }
    Ok(out)
}

async fn query_jsonb_fallback_provider_targets(
    pool: &PgPool,
    provider_lower: &str,
    external_ids_lower: &[String],
    allowed_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<(String, String), LocalMatchTarget>> {
    if external_ids_lower.is_empty() || allowed_library_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json_extract_sql = match provider_lower {
        "tmdb" => {
            "LOWER(BTRIM(COALESCE(e.provider_ids->>'Tmdb', e.provider_ids->>'tmdb', e.provider_ids->>'TMDB', '')))"
        }
        "imdb" => {
            "LOWER(BTRIM(COALESCE(e.provider_ids->>'Imdb', e.provider_ids->>'imdb', e.provider_ids->>'IMDB', '')))"
        }
        _ => return Ok(HashMap::new()),
    };
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        r#"SELECT e.type AS media_type,
                  {json_extract_sql} AS external_id,
                  e.id AS entity_id,
                  e.primary_version_id AS version_id
             FROM media_entities e
            WHERE e.library_id = ANY("#
    ));
    qb.push_bind(allowed_library_ids.to_vec());
    qb.push(
        r#")
              AND e.primary_version_id IS NOT NULL
              AND e.type IN ('Movie', 'Series')
              AND NOT EXISTS (
                  SELECT 1
                    FROM media_entity_provider_ids p
                   WHERE p.entity_id = e.id
                     AND LOWER(p.provider) = "#,
    );
    qb.push_bind(provider_lower);
    qb.push(format!(") AND {json_extract_sql} = ANY("));
    qb.push_bind(external_ids_lower.to_vec());
    qb.push(")");
    push_parental_rating_filter(&mut qb, "e", policy.parental_rating_limit);
    push_normalized_tag_filter(
        &mut qb,
        "e",
        normalized_tags,
        policy.tag_blocking_mode_inclusive,
    );
    qb.push(" ORDER BY e.primary_version_id ASC");

    let rows: Vec<(String, String, i64, i64)> = qb.build_query_as().fetch_all(pool).await?;
    let mut out = HashMap::with_capacity(rows.len());
    for (media_type, external_id, entity_id, version_id) in rows {
        out.entry((media_type, external_id))
            .or_insert(LocalMatchTarget {
                entity_id,
                version_id,
            });
    }
    Ok(out)
}

pub trait MatchEntry {
    fn match_key(&self) -> (i64, &str, Option<&str>, Option<&str>);
}

impl MatchEntry for ExternalListItemStub {
    fn match_key(&self) -> (i64, &str, Option<&str>, Option<&str>) {
        (
            self.id,
            &self.media_type,
            self.tmdb_id.as_deref(),
            self.imdb_id.as_deref(),
        )
    }
}

impl MatchEntry for ExternalListItemRow {
    fn match_key(&self) -> (i64, &str, Option<&str>, Option<&str>) {
        (
            self.id,
            &self.media_type,
            self.tmdb_id.as_deref(),
            self.imdb_id.as_deref(),
        )
    }
}

type ProviderKey = (String, String);

async fn provider_targets(
    pool: &PgPool,
    provider: &'static str,
    keys: &HashSet<ProviderKey>,
    libraries: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<ProviderKey, LocalMatchTarget>> {
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<_> = keys
        .iter()
        .map(|(_, id)| id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut found = query_indexed_provider_targets(pool, provider, &ids, libraries, policy).await?;
    let missing: Vec<_> = keys
        .iter()
        .filter(|key| !found.contains_key(*key))
        .map(|(_, id)| id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if !missing.is_empty() {
        let fallback =
            query_jsonb_fallback_provider_targets(pool, provider, &missing, libraries, policy)
                .await?;
        for (key, target) in fallback {
            found.entry(key).or_insert(target);
        }
    }
    Ok(found)
}

pub async fn match_items_to_local_targets(
    pool: &PgPool,
    entries: &[impl MatchEntry + Sync],
    allowed_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<i64, LocalMatchTarget>> {
    if allowed_library_ids.is_empty() || entries.is_empty() {
        return Ok(HashMap::new());
    }
    let keys: Vec<_> = entries
        .iter()
        .map(|entry| {
            let (id, kind, tmdb, imdb) = entry.match_key();
            let key = |raw| normalized_non_empty_lower(raw).map(|id| (kind.to_owned(), id));
            (id, key(tmdb), key(imdb))
        })
        .collect();
    let tmdb = keys.iter().filter_map(|(_, key, _)| key.clone()).collect();
    let primary = provider_targets(pool, "tmdb", &tmdb, allowed_library_ids, policy).await?;
    let imdb = keys
        .iter()
        .filter(|(_, key, _)| !key.as_ref().is_some_and(|key| primary.contains_key(key)))
        .filter_map(|(_, _, key)| key.clone())
        .collect();
    let secondary = provider_targets(pool, "imdb", &imdb, allowed_library_ids, policy).await?;
    Ok(keys
        .into_iter()
        .filter_map(|(id, tmdb, imdb)| {
            let target = tmdb
                .and_then(|key| primary.get(&key))
                .or_else(|| imdb.and_then(|key| secondary.get(&key)))?;
            Some((id, *target))
        })
        .collect())
}

/// Match entries of an external list to locally available primary media version
/// IDs inside `allowed_library_ids`, enforcing the caller's [`VisibilityPolicy`].
pub async fn match_items_to_local_versions(
    pool: &PgPool,
    entries: &[ExternalListItemRow],
    allowed_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<i64, i64>> {
    let targets = match_items_to_local_targets(pool, entries, allowed_library_ids, policy).await?;
    Ok(targets
        .into_iter()
        .map(|(item_id, target)| (item_id, target.version_id))
        .collect())
}

/// Bulk-check which `(media_type, tmdb_id)` and `(media_type, imdb_id_lower)`
/// keys already exist locally within `allowed_library_ids`. Uses
/// `media_entity_provider_ids_lookup_idx` directly and only checks JSONB for
/// entities without normalized provider rows.
pub async fn find_matched_provider_keys(
    pool: &PgPool,
    allowed_library_ids: &[i64],
    tmdb_pairs: &[(String, String)],
    imdb_pairs: &[(String, String)],
) -> AppResult<(HashSet<(String, String)>, HashSet<(String, String)>)> {
    if allowed_library_ids.is_empty() {
        return Ok((HashSet::new(), HashSet::new()));
    }

    async fn matched_keys(
        pool: &PgPool,
        libraries: &[i64],
        provider: &'static str,
        pairs: &[ProviderKey],
    ) -> AppResult<HashSet<ProviderKey>> {
        let normalize = |(kind, raw): &ProviderKey| {
            Some((kind.clone(), normalized_non_empty_lower(Some(raw))?))
        };
        let keys = pairs.iter().filter_map(normalize).collect();
        let found = provider_targets(
            pool,
            provider,
            &keys,
            libraries,
            VisibilityPolicy::default(),
        )
        .await?;
        Ok(pairs
            .iter()
            .filter_map(|pair| {
                let key = normalize(pair)?;
                found.contains_key(&key).then(|| {
                    if provider == "tmdb" {
                        pair.clone()
                    } else {
                        key
                    }
                })
            })
            .collect())
    }
    let tmdb = matched_keys(pool, allowed_library_ids, "tmdb", tmdb_pairs).await?;
    let imdb = matched_keys(pool, allowed_library_ids, "imdb", imdb_pairs).await?;
    Ok((tmdb, imdb))
}

pub async fn list_due_for_refresh(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> AppResult<Vec<ExternalListRow>> {
    let rows = sqlx::query_as::<_, ExternalListRow>(trusted_sql!(
        r#"SELECT {LIST_SELECT_COLS}
             FROM external_lists
            WHERE enabled = TRUE
              AND auto_refresh_hours > 0
              AND (
                  last_synced_at IS NULL
                  OR last_synced_at <= $1 - make_interval(hours => auto_refresh_hours)
              )
            ORDER BY last_synced_at ASC NULLS FIRST, id ASC"#
    ))
    .bind(now)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prepare_replacement_items_preserves_ids_and_enriched_fields_without_reuse() {
        let existing = vec![
            ExistingItemSnapshot {
                id: 1001,
                media_type: "Movie".into(),
                tmdb_id: Some("278".into()),
                imdb_id: Some("tt0111161".into()),
                overview: Some("已缓存的中文简介".into()),
                poster_url: Some("https://image.tmdb.org/t/p/w500/p1.jpg".into()),
                backdrop_url: Some("https://image.tmdb.org/t/p/w1280/b1.jpg".into()),
                genres: json!(["剧情", "犯罪"]),
            },
            ExistingItemSnapshot {
                id: 1002,
                media_type: "Series".into(),
                tmdb_id: None,
                imdb_id: Some("tt0903747".into()),
                overview: Some("毒师简介".into()),
                poster_url: Some("https://image.tmdb.org/t/p/w500/p2.jpg".into()),
                backdrop_url: None,
                genres: json!(["剧情"]),
            },
        ];

        let incoming = vec![
            UpsertExternalListItem {
                position: 1,
                media_type: "Movie".into(),
                title: "The Shawshank Redemption".into(),
                original_title: None,
                production_year: Some(1994),
                overview: None,
                community_rating: Some(9.3),
                tmdb_id: Some("278".into()),
                imdb_id: Some("tt0111161".into()),
                poster_url: None,
                backdrop_url: None,
                genres: json!([]),
            },
            UpsertExternalListItem {
                position: 2,
                media_type: "Series".into(),
                title: "Breaking Bad".into(),
                original_title: None,
                production_year: Some(2008),
                overview: Some("新简介".into()),
                community_rating: Some(9.5),
                tmdb_id: None,
                imdb_id: Some("TT0903747".into()),
                poster_url: None,
                backdrop_url: Some("https://image.tmdb.org/t/p/w1280/b2.jpg".into()),
                genres: json!(["犯罪"]),
            },
            UpsertExternalListItem {
                position: 3,
                media_type: "Movie".into(),
                title: "Brand New Movie".into(),
                original_title: None,
                production_year: Some(2025),
                overview: None,
                community_rating: None,
                tmdb_id: Some("999999".into()),
                imdb_id: None,
                poster_url: None,
                backdrop_url: None,
                genres: json!([]),
            },
        ];

        let prepared = prepare_replacement_items(&existing, &incoming);
        assert_eq!(prepared.len(), 3);

        assert_eq!(prepared[0].preserved_id, Some(1001));
        assert_eq!(prepared[0].overview.as_deref(), Some("已缓存的中文简介"));
        assert_eq!(
            prepared[0].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/p1.jpg")
        );
        assert_eq!(
            prepared[0].backdrop_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/b1.jpg")
        );
        assert_eq!(prepared[0].genres, json!(["剧情", "犯罪"]));

        assert_eq!(prepared[1].preserved_id, Some(1002));
        assert_eq!(prepared[1].overview.as_deref(), Some("新简介"));
        assert_eq!(
            prepared[1].poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/p2.jpg")
        );
        assert_eq!(
            prepared[1].backdrop_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w1280/b2.jpg")
        );
        assert_eq!(prepared[1].genres, json!(["犯罪"]));

        assert_eq!(prepared[2].preserved_id, None);
    }
}
