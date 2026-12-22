//! Chinese search token & pinyin sort key builders and batch backfill helpers.

use emby_core::{
    chinese::{build_search_tokens, pinyin_sort_key},
    error::AppResult,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const BACKFILL_BATCH_SIZE: i64 = 500;
const SEARCH_INDEX_BACKFILL_MARKER_KEY: &str = "search_index_backfill_v1";

/// Compute `(search_text, pinyin_sort_name)` for a `media_entities` row.
pub fn entity_search_and_sort_keys(
    name: &str,
    original_title: Option<&str>,
    sort_name: Option<&str>,
    extra_data: &Value,
) -> (String, String) {
    let series_name = extra_data.get("SeriesName").and_then(Value::as_str);
    let season_name = extra_data.get("SeasonName").and_then(Value::as_str);
    let parsed_name = extra_data.get("ParsedName").and_then(Value::as_str);
    let search_text = build_search_tokens(&[
        Some(name),
        original_title,
        sort_name,
        series_name,
        season_name,
        parsed_name,
    ]);
    let sort_key = pinyin_sort_key(name, sort_name);
    (search_text, sort_key)
}

/// Compute `search_text` for a `people` row.
pub fn person_search_text(name: &str) -> String {
    build_search_tokens(&[Some(name)])
}

/// Compute `(search_text, pinyin_sort_name)` for a `collections` row.
pub fn collection_search_and_sort_keys(name: &str) -> (String, String) {
    (
        build_search_tokens(&[Some(name)]),
        pinyin_sort_key(name, None),
    )
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchIndexBackfillStats {
    pub entities_updated: u64,
    pub people_updated: u64,
    pub collections_updated: u64,
}

/// Populate `search_text` and `pinyin_sort_name` across `media_entities`,
/// `people`, and `collections` in bounded batches.
///
/// When `force_all` is `false`, only rows with empty index keys are touched,
/// making startup backfill near-instant on already-indexed databases.
pub async fn backfill_search_indexes(
    pool: &PgPool,
    force_all: bool,
) -> AppResult<SearchIndexBackfillStats> {
    let mut stats = SearchIndexBackfillStats::default();
    if !force_all
        && crate::repo::settings::get(pool, SEARCH_INDEX_BACKFILL_MARKER_KEY)
            .await?
            .as_deref()
            == Some("done")
    {
        return Ok(stats);
    }

    // 1. media_entities
    let mut last_entity_id: Option<Uuid> = None;
    loop {
        #[derive(sqlx::FromRow)]
        struct EntityRow {
            id: Uuid,
            name: String,
            original_title: Option<String>,
            sort_name: Option<String>,
            extra_data: Value,
        }

        let rows: Vec<EntityRow> = if force_all {
            sqlx::query_as(
                r#"SELECT id, name, original_title, sort_name, extra_data
                   FROM media_entities
                   WHERE ($1::uuid IS NULL OR id > $1)
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_entity_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                r#"SELECT id, name, original_title, sort_name, extra_data
                   FROM media_entities
                   WHERE ($1::uuid IS NULL OR id > $1)
                     AND BTRIM(name) <> ''
                     AND (pinyin_sort_name = '' OR search_text = '')
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_entity_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        };
        if rows.is_empty() {
            break;
        }
        last_entity_id = rows.last().map(|row| row.id);

        let mut ids = Vec::with_capacity(rows.len());
        let mut search_texts = Vec::with_capacity(rows.len());
        let mut sort_names = Vec::with_capacity(rows.len());
        let mut src_names = Vec::with_capacity(rows.len());
        let mut src_original_titles = Vec::with_capacity(rows.len());
        let mut src_sort_names = Vec::with_capacity(rows.len());
        let mut src_series_names = Vec::with_capacity(rows.len());
        let mut src_season_names = Vec::with_capacity(rows.len());
        for row in rows {
            let (search_text, sort_key) = entity_search_and_sort_keys(
                &row.name,
                row.original_title.as_deref(),
                row.sort_name.as_deref(),
                &row.extra_data,
            );
            let series_name = row
                .extra_data
                .get("SeriesName")
                .and_then(Value::as_str)
                .map(str::to_string);
            let season_name = row
                .extra_data
                .get("SeasonName")
                .and_then(Value::as_str)
                .map(str::to_string);
            ids.push(row.id);
            search_texts.push(search_text);
            sort_names.push(sort_key);
            src_names.push(row.name);
            src_original_titles.push(row.original_title);
            src_sort_names.push(row.sort_name);
            src_series_names.push(series_name);
            src_season_names.push(season_name);
        }

        // Optimistic concurrency guard: only commit derived keys if the source
        // title columns have not changed since this batch was read (so a
        // concurrent scrape or rename can never be overwritten by stale keys).
        let affected = sqlx::query(
            r#"UPDATE media_entities AS target
               SET search_text = updates.search_text,
                   pinyin_sort_name = updates.pinyin_sort_name
               FROM UNNEST(
                   $1::uuid[],
                   $2::text[],
                   $3::text[],
                   $4::text[],
                   $5::text[],
                   $6::text[],
                   $7::text[],
                   $8::text[]
               ) AS updates(
                   id,
                   search_text,
                   pinyin_sort_name,
                   src_name,
                   src_original_title,
                   src_sort_name,
                   src_series_name,
                   src_season_name
               )
               WHERE target.id = updates.id
                 AND target.name = updates.src_name
                 AND target.original_title IS NOT DISTINCT FROM updates.src_original_title
                 AND target.sort_name IS NOT DISTINCT FROM updates.src_sort_name
                 AND (target.extra_data ->> 'SeriesName') IS NOT DISTINCT FROM updates.src_series_name
                 AND (target.extra_data ->> 'SeasonName') IS NOT DISTINCT FROM updates.src_season_name
                 AND ($9::boolean OR target.pinyin_sort_name = '' OR target.search_text = '')
                 AND (
                     target.search_text IS DISTINCT FROM updates.search_text
                     OR target.pinyin_sort_name IS DISTINCT FROM updates.pinyin_sort_name
                 )"#,
        )
        .bind(&ids)
        .bind(&search_texts)
        .bind(&sort_names)
        .bind(&src_names)
        .bind(&src_original_titles)
        .bind(&src_sort_names)
        .bind(&src_series_names)
        .bind(&src_season_names)
        .bind(force_all)
        .execute(pool)
        .await?
        .rows_affected();
        stats.entities_updated += affected;
    }

    // 2. people
    let mut last_person_id: Option<Uuid> = None;
    loop {
        #[derive(sqlx::FromRow)]
        struct PersonLite {
            id: Uuid,
            name: String,
        }

        let rows: Vec<PersonLite> = if force_all {
            sqlx::query_as(
                r#"SELECT id, name
                   FROM people
                   WHERE ($1::uuid IS NULL OR id > $1)
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_person_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                r#"SELECT id, name
                   FROM people
                   WHERE ($1::uuid IS NULL OR id > $1)
                     AND BTRIM(name) <> ''
                     AND search_text = ''
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_person_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        };
        if rows.is_empty() {
            break;
        }
        last_person_id = rows.last().map(|row| row.id);

        let mut ids = Vec::with_capacity(rows.len());
        let mut search_texts = Vec::with_capacity(rows.len());
        let mut src_names = Vec::with_capacity(rows.len());
        for row in rows {
            let search_text = person_search_text(&row.name);
            ids.push(row.id);
            search_texts.push(search_text);
            src_names.push(row.name);
        }

        let affected = sqlx::query(
            r#"UPDATE people AS target
               SET search_text = updates.search_text
               FROM UNNEST($1::uuid[], $2::text[], $3::text[])
                    AS updates(id, search_text, src_name)
               WHERE target.id = updates.id
                 AND target.name = updates.src_name
                 AND ($4::boolean OR target.search_text = '')
                 AND target.search_text IS DISTINCT FROM updates.search_text"#,
        )
        .bind(&ids)
        .bind(&search_texts)
        .bind(&src_names)
        .bind(force_all)
        .execute(pool)
        .await?
        .rows_affected();
        stats.people_updated += affected;
    }

    // 3. collections
    let mut last_collection_id: Option<Uuid> = None;
    loop {
        #[derive(sqlx::FromRow)]
        struct CollectionLite {
            id: Uuid,
            name: String,
        }

        let rows: Vec<CollectionLite> = if force_all {
            sqlx::query_as(
                r#"SELECT id, name
                   FROM collections
                   WHERE ($1::uuid IS NULL OR id > $1)
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_collection_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                r#"SELECT id, name
                   FROM collections
                   WHERE ($1::uuid IS NULL OR id > $1)
                     AND BTRIM(name) <> ''
                     AND (pinyin_sort_name = '' OR search_text = '')
                   ORDER BY id
                   LIMIT $2"#,
            )
            .bind(last_collection_id)
            .bind(BACKFILL_BATCH_SIZE)
            .fetch_all(pool)
            .await?
        };
        if rows.is_empty() {
            break;
        }
        last_collection_id = rows.last().map(|row| row.id);

        let mut ids = Vec::with_capacity(rows.len());
        let mut search_texts = Vec::with_capacity(rows.len());
        let mut sort_names = Vec::with_capacity(rows.len());
        let mut src_names = Vec::with_capacity(rows.len());
        for row in rows {
            let (search_text, sort_key) = collection_search_and_sort_keys(&row.name);
            ids.push(row.id);
            search_texts.push(search_text);
            sort_names.push(sort_key);
            src_names.push(row.name);
        }

        let affected = sqlx::query(
            r#"UPDATE collections AS target
               SET search_text = updates.search_text,
                   pinyin_sort_name = updates.pinyin_sort_name
               FROM UNNEST($1::uuid[], $2::text[], $3::text[], $4::text[])
                    AS updates(id, search_text, pinyin_sort_name, src_name)
               WHERE target.id = updates.id
                 AND target.name = updates.src_name
                 AND ($5::boolean OR target.pinyin_sort_name = '' OR target.search_text = '')
                 AND (
                     target.search_text IS DISTINCT FROM updates.search_text
                     OR target.pinyin_sort_name IS DISTINCT FROM updates.pinyin_sort_name
                 )"#,
        )
        .bind(&ids)
        .bind(&search_texts)
        .bind(&sort_names)
        .bind(&src_names)
        .bind(force_all)
        .execute(pool)
        .await?
        .rows_affected();
        stats.collections_updated += affected;
    }

    crate::repo::settings::set(pool, SEARCH_INDEX_BACKFILL_MARKER_KEY, "done").await?;
    Ok(stats)
}
