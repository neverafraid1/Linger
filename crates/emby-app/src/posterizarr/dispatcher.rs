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

const WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DispatchKey {
    Movie(i64),
    Season {
        series_entity_id: i64,
        season: i32,
    },
    Episode {
        series_entity_id: i64,
        season: i32,
        episode: i32,
    },
}

struct DispatchPlan {
    body: Value,
    check_key: DispatchKey,
    record_keys: Vec<DispatchKey>,
}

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

fn admit(
    seen: &DashMap<DispatchKey, Instant>,
    check_key: DispatchKey,
    record_keys: &[DispatchKey],
    force: bool,
    now: Instant,
) -> bool {
    if !force
        && seen
            .get(&check_key)
            .is_some_and(|last| now.duration_since(*last) < WINDOW)
    {
        return false;
    }
    for &key in record_keys {
        seen.insert(key, now);
    }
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
                if !cfg.enabled || !cfg.auto_dispatch {
                    continue;
                }
                let plan = tokio::select! {
                    _ = stop.changed() => break,
                    res = payload(&state, &event) => match res {
                        Ok(plan) => plan,
                        Err(_) => {
                            service.record(
                                "dispatch",
                                Some(event.item_id),
                                start,
                                Some("Item unavailable or ineligible"),
                            );
                            continue;
                        }
                    }
                };
                if !admit(&seen, plan.check_key, &plan.record_keys, event.force, start) {
                    continue;
                }
                let dispatch = async {
                    if !Arc::ptr_eq(&cfg, &service.config()) {
                        return Err("Configuration changed");
                    }
                    post_arr(&cfg, &plan.body).await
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

async fn payload(state: &AppState, event: &PosterizarrDispatchEvent) -> AppResult<DispatchPlan> {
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
        let key = DispatchKey::Movie(row.entity_id);
        return Ok(DispatchPlan {
            body: json!({
                "eventType": "Download", "isUpgrade": false, "movie": identity(&row)?,
                "movieFile": file(&row),
            }),
            check_key: key,
            record_keys: vec![key],
        });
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
    let season_key = DispatchKey::Season {
        series_entity_id: series.entity_id,
        season,
    };
    let episode_key = DispatchKey::Episode {
        series_entity_id: series.entity_id,
        season,
        episode: number,
    };
    let check_key = if row.r#type == "Episode" {
        episode_key
    } else {
        season_key
    };
    Ok(DispatchPlan {
        body: json!({
            "eventType": "Download", "isUpgrade": false, "series": identity(&series)?,
            "episodes": [{"id":episode.id, "title":episode.name, "seasonNumber":season, "episodeNumber":number}],
            "episodeFile": file(&episode),
        }),
        check_key,
        record_keys: vec![season_key, episode_key],
    })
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
    fn dedup_is_per_target_forceable_and_expires_after_120s() {
        let seen = DashMap::new();
        let now = Instant::now();
        let movie_a = DispatchKey::Movie(1);
        let movie_b = DispatchKey::Movie(2);
        assert!(admit(&seen, movie_a, &[movie_a], false, now));
        assert!(!admit(
            &seen,
            movie_a,
            &[movie_a],
            false,
            now + Duration::from_secs(119)
        ));
        assert!(admit(&seen, movie_b, &[movie_b], false, now));
        assert!(admit(&seen, movie_a, &[movie_a], false, now + WINDOW));
        assert!(admit(&seen, movie_a, &[movie_a], true, now + WINDOW));
    }

    #[test]
    fn tv_dedup_coalesces_series_season_and_representative_episode_but_keeps_distinct_seasons_and_episodes()
     {
        let seen = DashMap::new();
        let now = Instant::now();
        let s1 = DispatchKey::Season {
            series_entity_id: 10,
            season: 1,
        };
        let s2 = DispatchKey::Season {
            series_entity_id: 10,
            season: 2,
        };
        let s1e1 = DispatchKey::Episode {
            series_entity_id: 10,
            season: 1,
            episode: 1,
        };
        let s1e2 = DispatchKey::Episode {
            series_entity_id: 10,
            season: 1,
            episode: 2,
        };

        // Series dispatch (represented by S01E01) covers Season 1 and S01E01 within 120s.
        assert!(admit(&seen, s1, &[s1, s1e1], false, now));
        assert!(!admit(
            &seen,
            s1,
            &[s1, s1e1],
            false,
            now + Duration::from_secs(30)
        ));
        assert!(!admit(
            &seen,
            s1e1,
            &[s1, s1e1],
            false,
            now + Duration::from_secs(30)
        ));
        // Distinct season and distinct episode are still admitted.
        assert!(admit(
            &seen,
            s1e2,
            &[s1, s1e2],
            false,
            now + Duration::from_secs(30)
        ));
        assert!(admit(
            &seen,
            s2,
            &[s2],
            false,
            now + Duration::from_secs(30)
        ));

        // Reverse order: Episode S01E01 arriving first also suppresses redundant Series/Season 1 dispatch.
        let seen_rev = DashMap::new();
        assert!(admit(&seen_rev, s1e1, &[s1, s1e1], false, now));
        assert!(!admit(
            &seen_rev,
            s1,
            &[s1, s1e1],
            false,
            now + Duration::from_secs(30)
        ));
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
