//! Persisted remote TV episode catalogues used for virtual Emby episodes.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::{FromRow, PgPool, Postgres, QueryBuilder, Row};

use super::{VisibilityPolicy, items::PagedResult, normalize_policy_tags, policy_filter_sql};

#[derive(Debug, Clone)]
pub struct RemoteEpisodeCatalogEntry {
    pub season_number: i32,
    pub episode_number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub premiere_date: Option<DateTime<Utc>>,
    pub production_year: Option<i32>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RemoteEpisodeCatalogRow {
    pub series_id: i64,
    pub provider: String,
    pub season_number: i32,
    pub episode_number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub premiere_date: Option<DateTime<Utc>>,
    pub production_year: Option<i32>,
}

#[derive(Debug, Clone, Copy)]
pub enum VirtualEpisodeKind {
    Missing,
    Upcoming,
}

#[derive(sqlx::FromRow)]
pub struct VirtualEpisode {
    #[sqlx(flatten)]
    pub episode: RemoteEpisodeCatalogRow,
    pub series_name: String,
    pub series_image_tags: serde_json::Value,
}

/// Atomically replace one series' catalogue after a provider completed a
/// successful full lookup. Callers deliberately do not invoke this for a
/// failed lookup, preserving the last usable remote catalogue.
pub async fn replace_series_catalog(
    pool: &PgPool,
    series_id: i64,
    provider: &str,
    entries: &[RemoteEpisodeCatalogEntry],
) -> AppResult<()> {
    let mut transaction = pool.begin().await?;
    // Tier 2a: lock parent Series `media_versions` row FOR SHARE BEFORE
    // deleting/inserting `remote_episode_catalog` so PostgreSQL's implicit FK
    // `KEY SHARE` check never inverts lock order against Series hierarchy merge.
    let series_exists =
        sqlx::query_scalar::<_, i64>("SELECT id FROM media_versions WHERE id = $1 FOR SHARE")
            .bind(series_id)
            .fetch_optional(&mut *transaction)
            .await?;
    if series_exists.is_none() {
        transaction.commit().await?;
        return Ok(());
    }
    sqlx::query("DELETE FROM remote_episode_catalog WHERE series_id = $1")
        .bind(series_id)
        .execute(&mut *transaction)
        .await?;

    // A full catalogue can contain hundreds of episodes. Keep replacement
    // atomic while avoiding one database round trip per episode.
    for chunk in entries.chunks(1_000) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO remote_episode_catalog (\
             series_id, provider, season_number, episode_number, name, \
             overview, premiere_date, production_year, updated_at) ",
        );
        query.push_values(chunk, |mut row, entry| {
            row.push_bind(series_id)
                .push_bind(provider)
                .push_bind(entry.season_number)
                .push_bind(entry.episode_number)
                .push_bind(&entry.name)
                .push_bind(&entry.overview)
                .push_bind(entry.premiere_date)
                .push_bind(entry.production_year)
                .push("NOW()");
        });
        query.build().execute(&mut *transaction).await?;
    }

    transaction.commit().await?;
    Ok(())
}

pub async fn get_for_series_ids(
    pool: &PgPool,
    series_ids: &[i64],
) -> AppResult<Vec<RemoteEpisodeCatalogRow>> {
    if series_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, RemoteEpisodeCatalogRow>(
        r#"SELECT series_id, provider, season_number, episode_number, name,
                  overview, premiere_date, production_year
           FROM remote_episode_catalog
           WHERE series_id = ANY($1)
           ORDER BY premiere_date NULLS LAST, season_number, episode_number"#,
    )
    .bind(series_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Count and page narrow catalogue keys in one snapshot. The left join keeps
/// the count available even when the requested page is empty.
pub async fn virtual_episode_page(
    pool: &PgPool,
    visible_library_ids: &[i64],
    policy: VisibilityPolicy<'_>,
    series_id: Option<i64>,
    kind: VirtualEpisodeKind,
    start_index: i64,
    limit: Option<i64>,
) -> AppResult<PagedResult<VirtualEpisode>> {
    let tags = normalize_policy_tags(policy.blocked_tags);
    let visibility = policy_filter_sql(
        "series",
        "$3",
        "$4",
        "$5",
        tags.is_some(),
        policy.tag_blocking_mode_inclusive,
    );
    let comparison = match kind {
        VirtualEpisodeKind::Missing => "<=",
        VirtualEpisodeKind::Upcoming => ">",
    };
    let rows = sqlx::query(trusted_sql!(
        r#"WITH candidates AS (
               SELECT remote.series_id, remote.season_number, remote.episode_number,
                      remote.premiere_date, series.id AS entity_id
               FROM remote_episode_catalog remote
               JOIN media_versions version ON version.id = remote.series_id
               JOIN media_entities series ON series.id = version.entity_id
               WHERE series.type = 'Series' AND series.library_id = ANY($1)
                 AND ($2::bigint IS NULL OR remote.series_id = $2)
                 AND ({visibility})
                 AND remote.premiere_date {comparison} NOW()
                 AND NOT EXISTS (
                     SELECT 1 FROM media_entities episode
                     WHERE episode.type = 'Episode'
                       AND episode.series_id = remote.series_id
                       AND episode.parent_index_number = remote.season_number
                       AND episode.index_number = remote.episode_number
                 )
           ), page AS (
               SELECT * FROM candidates
               ORDER BY premiere_date, series_id, season_number, episode_number
               LIMIT $6 OFFSET $7
           )
           SELECT totals.total_count, page.series_id, page.season_number, page.episode_number,
                  page.premiere_date, remote.provider, remote.name, remote.overview,
                  remote.production_year, series.name AS series_name,
                  series.image_tags AS series_image_tags
           FROM (SELECT COUNT(*) AS total_count FROM candidates) totals
           LEFT JOIN page ON TRUE
           LEFT JOIN remote_episode_catalog remote USING (series_id, season_number, episode_number)
           LEFT JOIN media_entities series ON series.id = page.entity_id
           ORDER BY page.premiere_date, page.series_id, page.season_number, page.episode_number"#
    ))
    .bind(visible_library_ids)
    .bind(series_id)
    .bind(policy.parental_rating_limit)
    .bind(tags)
    .bind(policy.tag_blocking_mode_inclusive)
    .bind(limit.map(|n| n.max(0)))
    .bind(start_index.max(0))
    .fetch_all(pool)
    .await?;

    let mut items = Vec::with_capacity(rows.len());
    let mut total_count = 0;
    for row in rows {
        total_count = row.try_get("total_count")?;
        if row.try_get::<Option<i64>, _>("series_id")?.is_some() {
            items.push(VirtualEpisode::from_row(&row)?);
        }
    }
    Ok(PagedResult { items, total_count })
}
