use emby_core::error::AppResult;
use sqlx::PgPool;

pub struct AssetLookup<'a> {
    pub library_id: i64,
    pub item_type: &'a str,
    pub tmdb: Option<&'a str>,
    pub tvdb: Option<&'a str>,
    pub tagged: bool,
    pub folder: &'a str,
    pub title: &'a str,
    pub season: Option<i32>,
    pub episode: Option<i32>,
}

async fn find_indexed_assets(
    pool: &PgPool,
    key: &AssetLookup<'_>,
    root_type: &str,
) -> AppResult<Option<Vec<(i64, i64)>>> {
    let tmdb = key
        .tmdb
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase);
    let tvdb = key
        .tvdb
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase);
    if !key.tagged || (tmdb.is_none() && tvdb.is_none()) {
        return Ok(None);
    }

    let (roots_sql, param3, param4) = match (tmdb.as_deref(), tvdb.as_deref()) {
        (Some(tmdb_id), Some(tvdb_id)) => (
            r#"SELECT DISTINCT e.id, e.library_id
               FROM media_entities e
               WHERE e.library_id = $1 AND e.type = $2
                 AND EXISTS (
                     SELECT 1 FROM media_entity_provider_ids p
                     WHERE p.entity_id = e.id
                       AND lower(p.provider) = 'tmdb'
                       AND lower(p.external_id) = $3
                 )
                 AND EXISTS (
                     SELECT 1 FROM media_entity_provider_ids p
                     WHERE p.entity_id = e.id
                       AND lower(p.provider) = 'tvdb'
                       AND lower(p.external_id) = $4
                 )"#,
            tmdb_id,
            tvdb_id,
        ),
        (Some(tmdb_id), None) => (
            r#"SELECT DISTINCT e.id, e.library_id
               FROM media_entities e
               WHERE e.library_id = $1 AND e.type = $2
                 AND EXISTS (
                     SELECT 1 FROM media_entity_provider_ids p
                     WHERE p.entity_id = e.id
                       AND lower(p.provider) = $3
                       AND lower(p.external_id) = $4
                 )"#,
            "tmdb",
            tmdb_id,
        ),
        (None, Some(tvdb_id)) => (
            r#"SELECT DISTINCT e.id, e.library_id
               FROM media_entities e
               WHERE e.library_id = $1 AND e.type = $2
                 AND EXISTS (
                     SELECT 1 FROM media_entity_provider_ids p
                     WHERE p.entity_id = e.id
                       AND lower(p.provider) = $3
                       AND lower(p.external_id) = $4
                 )"#,
            "tvdb",
            tvdb_id,
        ),
        (None, None) => return Ok(None),
    };

    let sql = trusted_sql!(
        r#"WITH roots AS ({roots_sql}),
        targets AS (
            SELECT id FROM roots WHERE $5::text = $2
            UNION
            SELECT child.id FROM roots r
            JOIN media_versions sv ON sv.entity_id = r.id
            JOIN media_entities child ON child.series_id = sv.id AND child.library_id = r.library_id
            WHERE child.type = $5 AND (
                ($5 = 'Season' AND child.index_number = $6)
                OR ($5 = 'Episode' AND child.parent_index_number = $6 AND child.index_number = $7)
            )
        )
        SELECT e.primary_version_id, e.id, e.is_locked
        FROM targets t
        JOIN media_entities e ON e.id = t.id
        ORDER BY (NOT e.is_locked AND e.primary_version_id IS NOT NULL) DESC, e.id ASC
        LIMIT 3"#
    );
    let rows = sqlx::query_as::<_, (Option<i64>, i64, bool)>(sql)
        .bind(key.library_id)
        .bind(root_type)
        .bind(param3)
        .bind(param4)
        .bind(key.item_type)
        .bind(key.season)
        .bind(key.episode)
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let unlocked = rows
        .into_iter()
        .filter_map(|(primary_version_id, entity_id, is_locked)| {
            (!is_locked).then_some((primary_version_id?, entity_id))
        })
        .take(2)
        .collect();
    Ok(Some(unlocked))
}

// Return at most two best candidates. The caller rejects ambiguous matches.
pub async fn find_assets(pool: &PgPool, key: &AssetLookup<'_>) -> AppResult<Vec<(i64, i64)>> {
    let root_type = if key.item_type == "Movie" {
        "Movie"
    } else {
        "Series"
    };
    if let Some(indexed) = find_indexed_assets(pool, key, root_type).await? {
        return Ok(indexed);
    }
    let rows = sqlx::query_as::<_, (i64, i64)>(
        r#"WITH roots AS (
            SELECT DISTINCT e.id, e.library_id
            FROM media_entities e
            JOIN media_versions v ON v.entity_id = e.id
            WHERE e.library_id = $1 AND e.type = $2
              AND (NOT $10::boolean OR NOT EXISTS (
                  SELECT 1 FROM media_entity_provider_ids p WHERE p.entity_id = e.id
              ))
              AND ($3::text IS NULL OR e.provider_ids->>'Tmdb' = $3
                   OR (NOT $10::boolean AND e.provider_ids->>'Tmdb' IS NULL))
              AND ($4::text IS NULL OR e.provider_ids->>'Tvdb' = $4
                   OR (NOT $10 AND e.provider_ids->>'Tvdb' IS NULL))
              AND ($10 OR (
                $5::text <> '' AND (
                  lower(e.name) IN (lower($5), lower($6))
                  OR lower(e.name || ' (' || e.production_year || ')') = lower($6)
                  OR lower(regexp_replace(
                    CASE WHEN e.type = 'Movie'
                         THEN regexp_replace(v.path, '/[^/]+$', '')
                         ELSE rtrim(v.path, '/') END, '^.*/', ''
                  )) IN (lower($5), lower($6))
                )
              ))
        ), targets AS (
            SELECT id FROM roots WHERE $7::text = $2
            UNION
            SELECT child.id FROM roots r
            JOIN media_versions sv ON sv.entity_id = r.id
            JOIN media_entities child ON child.series_id = sv.id AND child.library_id = r.library_id
            WHERE child.type = $7 AND (
                ($7 = 'Season' AND child.index_number = $8)
                OR ($7 = 'Episode' AND child.parent_index_number = $8 AND child.index_number = $9)
            )
        )
        SELECT e.primary_version_id, e.id FROM targets t JOIN media_entities e ON e.id = t.id
        WHERE NOT e.is_locked AND e.primary_version_id IS NOT NULL
        LIMIT 2"#,
    )
    .bind(key.library_id)
    .bind(root_type)
    .bind(key.tmdb)
    .bind(key.tvdb)
    .bind(key.folder)
    .bind(key.title)
    .bind(key.item_type)
    .bind(key.season)
    .bind(key.episode)
    .bind(key.tagged)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
