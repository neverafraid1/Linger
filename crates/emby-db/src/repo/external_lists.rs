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

#[derive(FromRow)]
struct JoinedExternalListItemRow {
    item_id: i64,
    item_list_id: i64,
    item_position: i32,
    item_media_type: String,
    item_title: String,
    item_original_title: Option<String>,
    item_production_year: Option<i32>,
    item_overview: Option<String>,
    item_community_rating: Option<f32>,
    item_tmdb_id: Option<String>,
    item_imdb_id: Option<String>,
    item_poster_url: Option<String>,
    item_backdrop_url: Option<String>,
    item_genres: JsonValue,
    item_updated_at: DateTime<Utc>,
    list_id: i64,
    list_name: String,
    list_provider: String,
    list_source_url: String,
    list_source_list_id: String,
    list_output_mode: String,
    list_target_library_id: Option<i64>,
    list_target_collection_id: Option<i64>,
    list_show_missing_items: bool,
    list_collection_type: String,
    list_source_library_ids: Vec<i64>,
    list_pinned_item_ids: Vec<i64>,
    list_max_items: Option<i32>,
    list_auto_refresh_hours: i32,
    list_enabled: bool,
    list_last_synced_at: Option<DateTime<Utc>>,
    list_last_sync_status: String,
    list_last_error: Option<String>,
    list_total_entries: i32,
    list_matched_entries: i32,
    list_created_at: DateTime<Utc>,
    list_updated_at: DateTime<Utc>,
}

impl From<JoinedExternalListItemRow> for (ExternalListItemRow, ExternalListRow) {
    fn from(row: JoinedExternalListItemRow) -> Self {
        let item = ExternalListItemRow {
            id: row.item_id,
            list_id: row.item_list_id,
            position: row.item_position,
            media_type: row.item_media_type,
            title: row.item_title,
            original_title: row.item_original_title,
            production_year: row.item_production_year,
            overview: row.item_overview,
            community_rating: row.item_community_rating,
            tmdb_id: row.item_tmdb_id,
            imdb_id: row.item_imdb_id,
            poster_url: row.item_poster_url,
            backdrop_url: row.item_backdrop_url,
            genres: row.item_genres,
            updated_at: row.item_updated_at,
        };
        let list = ExternalListRow {
            id: row.list_id,
            name: row.list_name,
            provider: row.list_provider,
            source_url: row.list_source_url,
            source_list_id: row.list_source_list_id,
            output_mode: row.list_output_mode,
            target_library_id: row.list_target_library_id,
            target_collection_id: row.list_target_collection_id,
            show_missing_items: row.list_show_missing_items,
            collection_type: row.list_collection_type,
            source_library_ids: row.list_source_library_ids,
            pinned_item_ids: row.list_pinned_item_ids,
            max_items: row.list_max_items,
            auto_refresh_hours: row.list_auto_refresh_hours,
            enabled: row.list_enabled,
            last_synced_at: row.list_last_synced_at,
            last_sync_status: row.list_last_sync_status,
            last_error: row.list_last_error,
            total_entries: row.list_total_entries,
            matched_entries: row.list_matched_entries,
            created_at: row.list_created_at,
            updated_at: row.list_updated_at,
        };
        (item, list)
    }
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

pub async fn update(
    pool: &PgPool,
    id: i64,
    input: &UpdateExternalList<'_>,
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
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn set_targets(
    pool: &PgPool,
    id: i64,
    target_library_id: Option<i64>,
    target_collection_id: Option<i64>,
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE external_lists
              SET target_library_id = $2,
                  target_collection_id = $3,
                  updated_at = NOW()
            WHERE id = $1"#,
    )
    .bind(id)
    .bind(target_library_id)
    .bind(target_collection_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete(pool: &PgPool, id: i64) -> AppResult<bool> {
    let result = sqlx::query("DELETE FROM external_lists WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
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
) -> AppResult<()> {
    sqlx::query(
        r#"UPDATE external_lists
              SET last_sync_status = $2,
                  last_error = $3,
                  total_entries = $4,
                  matched_entries = $5,
                  last_synced_at = COALESCE($6, last_synced_at),
                  updated_at = NOW()
            WHERE id = $1"#,
    )
    .bind(id)
    .bind(status)
    .bind(last_error)
    .bind(total_entries)
    .bind(matched_entries)
    .bind(synced_at)
    .execute(pool)
    .await?;
    Ok(())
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
) -> AppResult<Option<(ExternalListItemRow, ExternalListRow)>> {
    let row = sqlx::query_as::<_, JoinedExternalListItemRow>(
        r#"SELECT eli.id AS item_id,
                  eli.list_id AS item_list_id,
                  eli.position AS item_position,
                  eli.media_type AS item_media_type,
                  eli.title AS item_title,
                  eli.original_title AS item_original_title,
                  eli.production_year AS item_production_year,
                  eli.overview AS item_overview,
                  eli.community_rating AS item_community_rating,
                  eli.tmdb_id AS item_tmdb_id,
                  eli.imdb_id AS item_imdb_id,
                  eli.poster_url AS item_poster_url,
                  eli.backdrop_url AS item_backdrop_url,
                  eli.genres AS item_genres,
                  eli.updated_at AS item_updated_at,
                  el.id AS list_id,
                  el.name AS list_name,
                  el.provider AS list_provider,
                  el.source_url AS list_source_url,
                  el.source_list_id AS list_source_list_id,
                  el.output_mode AS list_output_mode,
                  el.target_library_id AS list_target_library_id,
                  el.target_collection_id AS list_target_collection_id,
                  el.show_missing_items AS list_show_missing_items,
                  el.collection_type AS list_collection_type,
                  el.source_library_ids AS list_source_library_ids,
                  el.pinned_item_ids AS list_pinned_item_ids,
                  el.max_items AS list_max_items,
                  el.auto_refresh_hours AS list_auto_refresh_hours,
                  el.enabled AS list_enabled,
                  el.last_synced_at AS list_last_synced_at,
                  el.last_sync_status AS list_last_sync_status,
                  el.last_error AS list_last_error,
                  el.total_entries AS list_total_entries,
                  el.matched_entries AS list_matched_entries,
                  el.created_at AS list_created_at,
                  el.updated_at AS list_updated_at
             FROM external_list_items eli
             JOIN external_lists el ON el.id = eli.list_id
            WHERE eli.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into))
}

/// Match entries of an external list to locally available primary media version
/// IDs inside `allowed_library_ids`, enforcing the caller's [`VisibilityPolicy`].
///
/// Checks both normalized `media_entity_provider_ids` (case-insensitive) and
/// `media_entities.provider_ids` JSONB (so newly scanned NFO items also match
/// before background scraping finishes). Prefers TMDB matches over IMDb matches
/// and breaks ties deterministically by lowest `primary_version_id`. Returns an
/// empty map when `allowed_library_ids` is empty.
pub async fn match_items_to_local_versions(
    pool: &PgPool,
    list_id: i64,
    allowed_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
) -> AppResult<HashMap<i64, i64>> {
    if allowed_library_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let normalized_tags = normalize_policy_tags(policy.blocked_tags);
    let lib_ids = allowed_library_ids.to_vec();
    let mut qb = QueryBuilder::<Postgres>::new(
        r#"SELECT DISTINCT ON (eli.id)
                  eli.id AS list_item_id,
                  e.primary_version_id AS version_id
             FROM external_list_items eli
             JOIN (
                 SELECT p.entity_id,
                        p.media_type,
                        LOWER(p.provider) AS provider,
                        LOWER(BTRIM(p.external_id)) AS external_id,
                        0 AS source_rank
                   FROM media_entity_provider_ids p
                  WHERE p.library_id = ANY("#,
    );
    qb.push_bind(lib_ids.clone());
    qb.push(
        r#")
                    AND LOWER(p.provider) IN ('tmdb', 'imdb')
                 UNION ALL
                 SELECT e_tmdb.id AS entity_id,
                        e_tmdb.type AS media_type,
                        'tmdb' AS provider,
                        LOWER(BTRIM(COALESCE(e_tmdb.provider_ids->>'Tmdb', e_tmdb.provider_ids->>'tmdb', e_tmdb.provider_ids->>'TMDB'))) AS external_id,
                        1 AS source_rank
                   FROM media_entities e_tmdb
                  WHERE e_tmdb.library_id = ANY("#,
    );
    qb.push_bind(lib_ids.clone());
    qb.push(
        r#")
                    AND e_tmdb.primary_version_id IS NOT NULL
                    AND e_tmdb.type IN ('Movie', 'Series')
                    AND NULLIF(BTRIM(COALESCE(e_tmdb.provider_ids->>'Tmdb', e_tmdb.provider_ids->>'tmdb', e_tmdb.provider_ids->>'TMDB', '')), '') IS NOT NULL
                 UNION ALL
                 SELECT e_imdb.id AS entity_id,
                        e_imdb.type AS media_type,
                        'imdb' AS provider,
                        LOWER(BTRIM(COALESCE(e_imdb.provider_ids->>'Imdb', e_imdb.provider_ids->>'imdb', e_imdb.provider_ids->>'IMDB'))) AS external_id,
                        1 AS source_rank
                   FROM media_entities e_imdb
                  WHERE e_imdb.library_id = ANY("#,
    );
    qb.push_bind(lib_ids.clone());
    qb.push(
        r#")
                    AND e_imdb.primary_version_id IS NOT NULL
                    AND e_imdb.type IN ('Movie', 'Series')
                    AND NULLIF(BTRIM(COALESCE(e_imdb.provider_ids->>'Imdb', e_imdb.provider_ids->>'imdb', e_imdb.provider_ids->>'IMDB', '')), '') IS NOT NULL
             ) p
               ON p.media_type = eli.media_type
              AND (
                  (eli.tmdb_id IS NOT NULL AND p.provider = 'tmdb' AND p.external_id = LOWER(BTRIM(eli.tmdb_id)))
                  OR
                  (eli.imdb_id IS NOT NULL AND p.provider = 'imdb' AND p.external_id = LOWER(BTRIM(eli.imdb_id)))
              )
             JOIN media_entities e
               ON e.id = p.entity_id
              AND e.library_id = ANY("#,
    );
    qb.push_bind(lib_ids);
    qb.push(
        r#")
              AND e.primary_version_id IS NOT NULL
              AND e.type = eli.media_type
            WHERE eli.list_id = "#,
    );
    qb.push_bind(list_id);
    push_parental_rating_filter(&mut qb, "e", policy.parental_rating_limit);
    push_normalized_tag_filter(
        &mut qb,
        "e",
        normalized_tags,
        policy.tag_blocking_mode_inclusive,
    );
    qb.push(
        r#" ORDER BY eli.id,
                     CASE WHEN p.provider = 'tmdb' THEN 0 ELSE 1 END ASC,
                     p.source_rank ASC,
                     e.primary_version_id ASC"#,
    );

    let rows: Vec<(i64, i64)> = qb.build_query_as::<(i64, i64)>().fetch_all(pool).await?;
    Ok(rows.into_iter().collect())
}

/// Bulk-check which `(media_type, tmdb_id)` and `(media_type, imdb_id_lower)`
/// keys already exist locally (via `media_entity_provider_ids` or
/// `media_entities.provider_ids` JSONB) within `allowed_library_ids`. Used to
/// skip unnecessary upstream enrichment for locally available items.
pub async fn find_matched_provider_keys(
    pool: &PgPool,
    allowed_library_ids: &[i64],
    tmdb_pairs: &[(String, String)],
    imdb_pairs: &[(String, String)],
) -> AppResult<(HashSet<(String, String)>, HashSet<(String, String)>)> {
    if allowed_library_ids.is_empty() {
        return Ok((HashSet::new(), HashSet::new()));
    }

    let mut matched_tmdb = HashSet::new();
    if !tmdb_pairs.is_empty() {
        let types: Vec<&str> = tmdb_pairs.iter().map(|(t, _)| t.as_str()).collect();
        let ids: Vec<&str> = tmdb_pairs.iter().map(|(_, id)| id.as_str()).collect();
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT DISTINCT q.media_type, q.external_id
                 FROM UNNEST($1::text[], $2::text[]) AS q(media_type, external_id)
                 JOIN media_entities e
                   ON e.library_id = ANY($3)
                  AND e.primary_version_id IS NOT NULL
                  AND e.type = q.media_type
                WHERE EXISTS (
                          SELECT 1
                            FROM media_entity_provider_ids p
                           WHERE p.entity_id = e.id
                             AND p.library_id = ANY($3)
                             AND p.media_type = q.media_type
                             AND LOWER(p.provider) = 'tmdb'
                             AND LOWER(BTRIM(p.external_id)) = LOWER(BTRIM(q.external_id))
                      )
                   OR LOWER(BTRIM(COALESCE(e.provider_ids->>'Tmdb', e.provider_ids->>'tmdb', e.provider_ids->>'TMDB', ''))) = LOWER(BTRIM(q.external_id))"#,
        )
        .bind(&types)
        .bind(&ids)
        .bind(allowed_library_ids)
        .fetch_all(pool)
        .await?;
        matched_tmdb.extend(rows);
    }

    let mut matched_imdb = HashSet::new();
    if !imdb_pairs.is_empty() {
        let types: Vec<&str> = imdb_pairs.iter().map(|(t, _)| t.as_str()).collect();
        let ids: Vec<String> = imdb_pairs
            .iter()
            .map(|(_, id)| id.to_ascii_lowercase())
            .collect();
        let rows: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT DISTINCT q.media_type, q.external_id
                 FROM UNNEST($1::text[], $2::text[]) AS q(media_type, external_id)
                 JOIN media_entities e
                   ON e.library_id = ANY($3)
                  AND e.primary_version_id IS NOT NULL
                  AND e.type = q.media_type
                WHERE EXISTS (
                          SELECT 1
                            FROM media_entity_provider_ids p
                           WHERE p.entity_id = e.id
                             AND p.library_id = ANY($3)
                             AND p.media_type = q.media_type
                             AND LOWER(p.provider) = 'imdb'
                             AND LOWER(BTRIM(p.external_id)) = q.external_id
                      )
                   OR LOWER(BTRIM(COALESCE(e.provider_ids->>'Imdb', e.provider_ids->>'imdb', e.provider_ids->>'IMDB', ''))) = q.external_id"#,
        )
        .bind(&types)
        .bind(&ids)
        .bind(allowed_library_ids)
        .fetch_all(pool)
        .await?;
        matched_imdb.extend(rows);
    }

    Ok((matched_tmdb, matched_imdb))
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
