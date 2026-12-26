//! Parent provider context and transactional propagation of renamed TV folders.
use sqlx::PgPool;

#[derive(sqlx::FromRow)]
pub struct SeriesHierarchy {
    pub provider_ids: serde_json::Value,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
}

pub async fn series_hierarchy(
    pool: &PgPool,
    item_id: i64,
) -> sqlx::Result<Option<SeriesHierarchy>> {
    sqlx::query_as(
        r#"SELECT series_entity.provider_ids,
                  item_entity.parent_index_number,
                  item_entity.index_number
           FROM media_versions item_version
           JOIN media_entities item_entity ON item_entity.id = item_version.entity_id
           JOIN media_versions series_version ON series_version.id = item_entity.series_id
           JOIN media_entities series_entity ON series_entity.id = series_version.entity_id
           WHERE item_version.id = $1"#,
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
}

type EntitySearchKeyRow = (
    i64,
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
);

async fn propagate_extra_name_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    locked_ids: &[i64],
    extra_key: &str,
    new_name: &str,
) -> sqlx::Result<()> {
    if locked_ids.is_empty() {
        return Ok(());
    }
    let updated_rows: Vec<EntitySearchKeyRow> = sqlx::query_as(
        r#"UPDATE media_entities
               SET extra_data = jsonb_set(
                       CASE
                           WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                           THEN COALESCE(extra_data, '{}'::jsonb)
                           ELSE '{}'::jsonb
                       END,
                       ARRAY[$2::text],
                       to_jsonb($3::text),
                       true
                   ),
                   date_modified = NOW()
               WHERE id = ANY($1)
                 AND (
                       (CASE
                            WHEN jsonb_typeof(COALESCE(extra_data, '{}'::jsonb)) = 'object'
                            THEN COALESCE(extra_data, '{}'::jsonb)
                            ELSE '{}'::jsonb
                        END) ->> $2
                   ) IS DISTINCT FROM $3
               RETURNING id, name, original_title, sort_name, extra_data"#,
    )
    .bind(locked_ids)
    .bind(extra_key)
    .bind(new_name)
    .fetch_all(&mut **tx)
    .await?;
    refresh_entity_search_keys_tx(tx, &updated_rows).await
}

pub async fn propagate_series_name(
    pool: &PgPool,
    series_id: i64,
    series_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2c: lock target entities in ascending ID order before updating so
    // name propagation never deadlocks against concurrent playstate/metadata writes.
    let locked_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM media_entities WHERE series_id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(series_id)
    .fetch_all(&mut *tx)
    .await?;
    propagate_extra_name_in_tx(&mut tx, &locked_ids, "SeriesName", series_name).await?;
    tx.commit().await?;
    Ok(())
}

async fn refresh_entity_search_keys_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rows: &[EntitySearchKeyRow],
) -> sqlx::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut search_texts = Vec::with_capacity(rows.len());
    let mut sort_names = Vec::with_capacity(rows.len());
    for (id, name, original_title, sort_name, extra_data) in rows {
        let (search_text, pinyin_sort_name) =
            crate::repo::search_index::entity_search_and_sort_keys(
                name,
                original_title.as_deref(),
                sort_name.as_deref(),
                extra_data,
            );
        ids.push(*id);
        search_texts.push(search_text);
        sort_names.push(pinyin_sort_name);
    }
    sqlx::query(
        r#"UPDATE media_entities AS target
           SET search_text = updates.search_text,
               pinyin_sort_name = updates.pinyin_sort_name
           FROM UNNEST($1::bigint[], $2::text[], $3::text[])
                AS updates(id, search_text, pinyin_sort_name)
           WHERE target.id = updates.id
             AND (
                 target.search_text IS DISTINCT FROM updates.search_text
                 OR target.pinyin_sort_name IS DISTINCT FROM updates.pinyin_sort_name
             )"#,
    )
    .bind(&ids)
    .bind(&search_texts)
    .bind(&sort_names)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn propagate_season_name(
    pool: &PgPool,
    season_id: i64,
    season_name: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Tier 2a -> Tier 2c: lock season version first, then all affected entities
    // in ascending ID order before updating.
    let season_entity_id: Option<i64> =
        sqlx::query_scalar("SELECT entity_id FROM media_versions WHERE id = $1 FOR SHARE")
            .bind(season_id)
            .fetch_optional(&mut *tx)
            .await?;
    let locked_ids: Vec<i64> = sqlx::query_scalar(
        r#"SELECT id
             FROM media_entities
            WHERE ($1::bigint IS NOT NULL AND id = $1)
               OR season_id = $2
            ORDER BY id
            FOR UPDATE"#,
    )
    .bind(season_entity_id)
    .bind(season_id)
    .fetch_all(&mut *tx)
    .await?;
    propagate_extra_name_in_tx(&mut tx, &locked_ids, "SeasonName", season_name).await?;
    tx.commit().await?;
    Ok(())
}
