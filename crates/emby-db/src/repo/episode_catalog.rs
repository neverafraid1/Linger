//! Persisted remote TV episode catalogues used for virtual Emby episodes.

use chrono::{DateTime, Utc};
use emby_core::error::AppResult;
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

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
    pub series_id: Uuid,
    pub provider: String,
    pub season_number: i32,
    pub episode_number: i32,
    pub name: Option<String>,
    pub overview: Option<String>,
    pub premiere_date: Option<DateTime<Utc>>,
    pub production_year: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::FromRow)]
pub struct LocalEpisodeKey {
    pub series_id: Uuid,
    pub season_number: i32,
    pub episode_number: i32,
}

/// Atomically replace one series' catalogue after a provider completed a
/// successful full lookup. Callers deliberately do not invoke this for a
/// failed lookup, preserving the last usable remote catalogue.
pub async fn replace_series_catalog(
    pool: &PgPool,
    series_id: Uuid,
    provider: &str,
    entries: &[RemoteEpisodeCatalogEntry],
) -> AppResult<()> {
    let mut transaction = pool.begin().await?;
    // Tier 2a: lock parent Series `media_versions` row FOR SHARE BEFORE
    // deleting/inserting `remote_episode_catalog` so PostgreSQL's implicit FK
    // `KEY SHARE` check never inverts lock order against Series hierarchy merge.
    let series_exists =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM media_versions WHERE id = $1 FOR SHARE")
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
    series_ids: &[Uuid],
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

pub async fn local_episode_keys(
    pool: &PgPool,
    series_ids: &[Uuid],
) -> AppResult<Vec<LocalEpisodeKey>> {
    if series_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, LocalEpisodeKey>(
        r#"SELECT series_id,
                  parent_index_number AS season_number,
                  index_number AS episode_number
           FROM media_entities
           WHERE type = 'Episode'
             AND series_id = ANY($1)
             AND parent_index_number IS NOT NULL
             AND index_number IS NOT NULL"#,
    )
    .bind(series_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
