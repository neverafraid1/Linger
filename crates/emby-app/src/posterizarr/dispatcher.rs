use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use dashmap::DashMap;
use emby_core::{
    error::{AppError, AppResult},
    posterizarr::PosterizarrDispatchEvent,
    state::AppState,
};
use emby_db::{
    models::MediaItemRow,
    repo::{items, libraries},
};
use emby_metadata::scraper::{ScrapeOptions, ScrapeOutcome};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{PosterizarrService, post_arr};

const WINDOW: Duration = Duration::from_secs(60);

pub async fn emit_for_outcome(
    state: &AppState,
    item_id: i64,
    outcome: &ScrapeOutcome,
    force: bool,
) {
    if !matches!(
        outcome,
        ScrapeOutcome::Updated {
            posterizarr_dispatch_needed: true,
            ..
        }
    ) || state.posterizarr_dispatch_tx.is_none()
    {
        return;
    }
    // A provider match can bind a new version to another entity.
    if let Ok(Some(row)) = items::get_by_id(&state.db, item_id).await {
        state.emit_posterizarr_dispatch(PosterizarrDispatchEvent {
            item_id,
            entity_id: row.entity_id,
            library_id: row.library_id,
            item_type: row.r#type,
            force,
        });
    }
}

fn admit(seen: &DashMap<i64, Instant>, id: i64, force: bool, now: Instant) -> bool {
    if !force
        && seen
            .get(&id)
            .is_some_and(|last| now.duration_since(*last) < WINDOW)
    {
        return false;
    }
    seen.insert(id, now);
    true
}

pub async fn run(
    state: AppState,
    service: Arc<PosterizarrService>,
    mut rx: mpsc::Receiver<PosterizarrDispatchEvent>,
    mut stop: watch::Receiver<bool>,
) {
    let seen = DashMap::new();
    let mut prune = tokio::time::interval(WINDOW);
    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = prune.tick() => seen.retain(|_, last: &mut Instant| last.elapsed() < WINDOW),
            event = rx.recv() => {
                let Some(event) = event else { break };
                let cfg = service.config();
                let start = Instant::now();
                if !cfg.enabled || !cfg.auto_dispatch || !admit(&seen, event.entity_id, event.force, start) {
                    continue;
                }
                let dispatch = async {
                    let body = payload(&state, &event).await.map_err(|_| "Item unavailable or ineligible")?;
                    if !Arc::ptr_eq(&cfg, &service.config()) {
                        return Err("Configuration changed");
                    }
                    post_arr(&cfg, &body).await
                };
                tokio::select! {
                    _ = stop.changed() => break,
                    result = dispatch => service.record("dispatch", Some(event.item_id), start, result.err()),
                }
            }
        }
    }
}

fn unavailable() -> AppError {
    AppError::NotFound("Missing media identity".into())
}

async fn item(state: &AppState, id: Option<i64>, library: i64) -> AppResult<MediaItemRow> {
    items::get_by_id(&state.db, id.ok_or_else(unavailable)?)
        .await?
        .filter(|row| row.library_id == library)
        .ok_or_else(unavailable)
}

async fn payload(state: &AppState, event: &PosterizarrDispatchEvent) -> AppResult<Value> {
    let row = item(state, Some(event.item_id), event.library_id).await?;
    let lib = libraries::get_by_id(&state.db, row.library_id)
        .await?
        .ok_or_else(unavailable)?;
    if row.is_locked()
        || row.entity_id != event.entity_id
        || row.r#type != event.item_type
        || !ScrapeOptions::from_library_options(&lib.options, &row.r#type)
            .image_fetcher_order
            .iter()
            .any(|source| source.eq_ignore_ascii_case("Posterizarr"))
    {
        return Err(unavailable());
    }
    if row.r#type == "Movie" {
        return Ok(json!({
            "eventType": "Download", "isUpgrade": false, "movie": identity(&row)?,
            "movieFile": file(&row),
        }));
    }
    let episode = representative(state, &row).await?;
    let series_id = if row.r#type == "Series" {
        Some(row.id)
    } else {
        row.series_id.or(episode.series_id)
    };
    let series = item(state, series_id, row.library_id).await?;
    if series.r#type != "Series" || episode.r#type != "Episode" {
        return Err(unavailable());
    }
    let season = match episode.parent_index_number {
        Some(number) => number,
        None => item(state, episode.season_id, row.library_id)
            .await?
            .index_number
            .ok_or_else(unavailable)?,
    };
    let number = episode.index_number.ok_or_else(unavailable)?;
    Ok(json!({
        "eventType": "Download", "isUpgrade": false, "series": identity(&series)?,
        "episodes": [{"id":episode.id, "title":episode.name, "seasonNumber":season, "episodeNumber":number}],
        "episodeFile": file(&episode),
    }))
}

async fn representative(state: &AppState, row: &MediaItemRow) -> AppResult<MediaItemRow> {
    let grouped = match row.r#type.as_str() {
        "Episode" => return item(state, Some(row.id), row.library_id).await,
        "Season" => items::get_episode_ids_by_seasons(&state.db, &[row.id]).await?,
        "Series" => items::get_episode_ids_by_series(&state.db, &[row.id]).await?,
        _ => return Err(unavailable()),
    };
    let first = grouped.get(&row.id).and_then(|v| v.first()).copied();
    item(state, first, row.library_id).await
}

fn file(row: &MediaItemRow) -> Value {
    let path = row.path.as_deref().unwrap_or_default();
    json!({"id":row.id, "path":path, "relativePath":Path::new(path).file_name().and_then(|s| s.to_str())})
}

fn external(ids: &Value, key: &str) -> Option<u64> {
    ids[key]
        .as_u64()
        .or_else(|| ids[key].as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn identity(row: &MediaItemRow) -> AppResult<Value> {
    let tmdb = external(&row.provider_ids, "Tmdb");
    let tvdb = external(&row.provider_ids, "Tvdb");
    let imdb = row.provider_ids["Imdb"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if row.name.trim().is_empty() || (tmdb.is_none() && tvdb.is_none() && imdb.is_none()) {
        return Err(unavailable());
    }
    let path = row.path.as_deref().unwrap_or_default();
    let folder = if row.r#type == "Movie" {
        Path::new(path)
            .parent()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
    } else {
        path
    };
    Ok(json!({
        "id":row.id, "title":row.name, "year":row.production_year, "path":folder, "folderPath":folder,
        "tmdbId":tmdb, "tvdbId":tvdb, "imdbId":imdb,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_is_per_entity_forceable_and_expires() {
        let seen = DashMap::new();
        let now = Instant::now();
        assert!(admit(&seen, 1, false, now));
        assert!(!admit(&seen, 1, false, now + Duration::from_secs(59)));
        assert!(admit(&seen, 2, false, now));
        assert!(admit(&seen, 1, false, now + WINDOW));
        assert!(admit(&seen, 1, true, now + WINDOW));
    }

    #[test]
    fn ids_accept_numbers_and_decimal_strings() {
        for value in [json!("33"), json!(33)] {
            assert_eq!(external(&json!({"Tmdb":value}), "Tmdb"), Some(33));
        }
        for value in [json!(""), json!(-2), json!(0), Value::Null] {
            assert_eq!(external(&json!({"Tvdb":value}), "Tvdb"), None);
        }
    }
}
