use std::{
    collections::{HashSet, VecDeque},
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

use super::{PostArrError, PosterizarrService, post_arr};

const WINDOW: Duration = Duration::from_secs(120);
const MAX_EPISODE_BATCH: usize = 50;
const MAX_BATCH_SCAN: usize = 200;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EpisodeBatchTarget {
    library_id: i64,
    series_entity_id: i64,
    season: i32,
}

struct DispatchPlan {
    body: Value,
    check_key: DispatchKey,
    record_keys: Vec<DispatchKey>,
    episode_batch: Option<(EpisodeBatchTarget, i32)>,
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

fn rollback_admitted(
    seen: &DashMap<DispatchKey, Instant>,
    record_keys: &[DispatchKey],
    admitted_at: Instant,
) {
    for &key in record_keys {
        seen.remove_if(&key, |_, recorded| *recorded == admitted_at);
    }
}

fn tv_check_key(
    item_type: &str,
    dispatch_episodes: bool,
    season_key: DispatchKey,
    episode_key: DispatchKey,
) -> DispatchKey {
    if dispatch_episodes && item_type == "Episode" {
        episode_key
    } else {
        season_key
    }
}

fn pop_ready_event(
    pending: &mut VecDeque<PosterizarrDispatchEvent>,
    rx: &mut mpsc::Receiver<PosterizarrDispatchEvent>,
) -> Option<PosterizarrDispatchEvent> {
    pending.pop_front().or_else(|| rx.try_recv().ok())
}

fn append_episode_from_plan(target_body: &mut Value, extra_body: Value) {
    if let Some(target_episodes) = target_body
        .get_mut("episodes")
        .and_then(Value::as_array_mut)
        && let Some(extra_episode) = extra_body
            .get("episodes")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .cloned()
    {
        target_episodes.push(extra_episode);
    }
}

/// Opportunistically drain already-queued episode events for the same
/// `(series_entity_id, season)` into one Sonarr-style `episodes` array without
/// blocking, preserving unrelated events in FIFO order.
async fn collect_episode_batch<F, Fut>(
    plan: &mut DispatchPlan,
    pending: &mut VecDeque<PosterizarrDispatchEvent>,
    rx: &mut mpsc::Receiver<PosterizarrDispatchEvent>,
    seen: &DashMap<DispatchKey, Instant>,
    start: Instant,
    mut resolve: F,
) -> Vec<i64>
where
    F: FnMut(PosterizarrDispatchEvent) -> Fut,
    Fut: std::future::Future<Output = AppResult<DispatchPlan>>,
{
    let Some((target, first_episode)) = plan.episode_batch else {
        return Vec::new();
    };
    let mut included = HashSet::from([first_episode]);
    let mut deferred = VecDeque::new();
    let mut unavailable_ids = Vec::new();
    let mut scanned = 0usize;

    while included.len() < MAX_EPISODE_BATCH && scanned < MAX_BATCH_SCAN {
        let Some(candidate) = pop_ready_event(pending, rx) else {
            break;
        };
        scanned += 1;
        if candidate.item_type != "Episode" || candidate.library_id != target.library_id {
            deferred.push_back(candidate);
            continue;
        }
        let candidate_plan = match resolve(candidate.clone()).await {
            Ok(plan) => plan,
            Err(_) => {
                unavailable_ids.push(candidate.item_id);
                continue;
            }
        };
        let Some((candidate_target, episode_number)) = candidate_plan.episode_batch else {
            deferred.push_back(candidate);
            continue;
        };
        if candidate_target != target {
            deferred.push_back(candidate);
            continue;
        }
        if included.contains(&episode_number) {
            continue;
        }
        if !admit(
            seen,
            candidate_plan.check_key,
            &candidate_plan.record_keys,
            candidate.force,
            start,
        ) {
            continue;
        }
        for key in candidate_plan.record_keys {
            if !plan.record_keys.contains(&key) {
                plan.record_keys.push(key);
            }
        }
        included.insert(episode_number);
        append_episode_from_plan(&mut plan.body, candidate_plan.body);
    }

    deferred.append(pending);
    *pending = deferred;
    unavailable_ids
}

struct DispatchLoop {
    seen: DashMap<DispatchKey, Instant>,
    pending: VecDeque<PosterizarrDispatchEvent>,
    rx: mpsc::Receiver<PosterizarrDispatchEvent>,
    prune: tokio::time::Interval,
}

impl DispatchLoop {
    fn new(rx: mpsc::Receiver<PosterizarrDispatchEvent>) -> Self {
        Self {
            seen: DashMap::new(),
            pending: VecDeque::new(),
            rx,
            prune: tokio::time::interval(WINDOW),
        }
    }

    async fn next_event(
        &mut self,
        stop: &mut watch::Receiver<bool>,
    ) -> Option<PosterizarrDispatchEvent> {
        loop {
            if *stop.borrow() {
                return None;
            }
            if let Some(queued) = self.pending.pop_front() {
                return Some(queued);
            }
            tokio::select! {
                biased;
                _ = stop.changed() => return None,
                _ = self.prune.tick() => {
                    self.seen.retain(|_, last: &mut Instant| last.elapsed() < WINDOW);
                }
                event = self.rx.recv() => return event,
            }
        }
    }

    async fn handle_event(
        &mut self,
        state: &AppState,
        service: &PosterizarrService,
        stop: &mut watch::Receiver<bool>,
        event: PosterizarrDispatchEvent,
    ) -> bool {
        let cfg = service.config();
        let start = Instant::now();
        if !cfg.enabled || !cfg.auto_dispatch {
            self.pending.clear();
            return true;
        }
        let mut plan = tokio::select! {
            _ = stop.changed() => return false,
            res = payload(state, &event, cfg.dispatch_episodes) => match res {
                Ok(plan) => plan,
                Err(_) => {
                    service.record(
                        "dispatch",
                        Some(event.item_id),
                        start,
                        Some("Item unavailable or ineligible"),
                    );
                    return true;
                }
            }
        };
        if !admit(
            &self.seen,
            plan.check_key,
            &plan.record_keys,
            event.force,
            start,
        ) {
            return true;
        }
        if cfg.dispatch_episodes && plan.episode_batch.is_some() {
            let unavailable = tokio::select! {
                _ = stop.changed() => return false,
                ids = collect_episode_batch(
                    &mut plan,
                    &mut self.pending,
                    &mut self.rx,
                    &self.seen,
                    start,
                    |candidate| async move { payload(state, &candidate, true).await },
                ) => ids,
            };
            for item_id in unavailable {
                service.record(
                    "dispatch",
                    Some(item_id),
                    start,
                    Some("Item unavailable or ineligible"),
                );
            }
        }
        let dispatch = async {
            if !Arc::ptr_eq(&cfg, &service.config()) {
                return Err(PostArrError {
                    message: "Configuration changed",
                    retryable: true,
                });
            }
            post_arr(&cfg, &plan.body).await
        };
        tokio::select! {
            _ = stop.changed() => false,
            result = dispatch => {
                if let Err(err) = &result
                    && err.retryable
                {
                    rollback_admitted(&self.seen, &plan.record_keys, start);
                }
                service.record(
                    "dispatch",
                    Some(event.item_id),
                    start,
                    result.err().map(|err| err.message),
                );
                true
            }
        }
    }
}

pub async fn run(
    state: AppState,
    service: Arc<PosterizarrService>,
    rx: mpsc::Receiver<PosterizarrDispatchEvent>,
    mut stop: watch::Receiver<bool>,
) {
    let mut runner = DispatchLoop::new(rx);
    while let Some(event) = runner.next_event(&mut stop).await {
        if !runner
            .handle_event(&state, &service, &mut stop, event)
            .await
        {
            break;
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

async fn payload(
    state: &AppState,
    event: &PosterizarrDispatchEvent,
    dispatch_episodes: bool,
) -> AppResult<DispatchPlan> {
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
            episode_batch: None,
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
    let check_key = tv_check_key(&row.r#type, dispatch_episodes, season_key, episode_key);
    let episode_batch = (dispatch_episodes && row.r#type == "Episode").then_some((
        EpisodeBatchTarget {
            library_id: row.library_id,
            series_entity_id: series.entity_id,
            season,
        },
        number,
    ));
    Ok(DispatchPlan {
        body: json!({
            "eventType": "Download", "isUpgrade": false, "series": identity(&series)?,
            "episodes": [{"id":episode.id, "title":episode.name, "seasonNumber":season, "episodeNumber":number}],
            "episodeFile": file(&episode),
        }),
        check_key,
        record_keys: vec![season_key, episode_key],
        episode_batch,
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
    fn tv_dedup_coalesces_episodes_to_season_when_dispatch_episodes_disabled() {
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

        let mut admitted_s1 = 0;
        for ep in 1..=155 {
            let ep_key = DispatchKey::Episode {
                series_entity_id: 10,
                season: 1,
                episode: ep,
            };
            let check = tv_check_key("Episode", false, s1, ep_key);
            assert_eq!(check, s1);
            if admit(
                &seen,
                check,
                &[s1, ep_key],
                false,
                now + Duration::from_secs(1),
            ) {
                admitted_s1 += 1;
            }
        }
        assert_eq!(admitted_s1, 1);

        // Season 2 still dispatches once, and force=true still bypasses dedup.
        let s2e1 = DispatchKey::Episode {
            series_entity_id: 10,
            season: 2,
            episode: 1,
        };
        assert!(admit(
            &seen,
            tv_check_key("Episode", false, s2, s2e1),
            &[s2, s2e1],
            false,
            now + Duration::from_secs(1)
        ));
        assert!(admit(
            &seen,
            tv_check_key("Episode", false, s1, s2e1),
            &[s1],
            true,
            now + Duration::from_secs(2)
        ));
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
        assert_eq!(tv_check_key("Episode", true, s1, s1e1), s1e1);
        assert_eq!(tv_check_key("Season", true, s1, s1e1), s1);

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
        // Distinct season and distinct episode are still admitted when dispatch_episodes is enabled.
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

    fn episode_event(item_id: i64, library_id: i64) -> PosterizarrDispatchEvent {
        PosterizarrDispatchEvent {
            item_id,
            entity_id: item_id,
            library_id,
            item_type: "Episode".into(),
            force: false,
        }
    }

    fn episode_plan(
        item_id: i64,
        library_id: i64,
        series_entity_id: i64,
        season: i32,
        episode: i32,
    ) -> DispatchPlan {
        let season_key = DispatchKey::Season {
            series_entity_id,
            season,
        };
        let episode_key = DispatchKey::Episode {
            series_entity_id,
            season,
            episode,
        };
        DispatchPlan {
            body: json!({
                "eventType": "Download",
                "isUpgrade": false,
                "series": {"id": series_entity_id, "title": "Show", "tmdbId": 1396},
                "episodes": [{"id": item_id, "title": format!("Ep {episode}"), "seasonNumber": season, "episodeNumber": episode}],
                "episodeFile": {"id": item_id},
            }),
            check_key: episode_key,
            record_keys: vec![season_key, episode_key],
            episode_batch: Some((
                EpisodeBatchTarget {
                    library_id,
                    series_entity_id,
                    season,
                },
                episode,
            )),
        }
    }

    #[tokio::test]
    async fn episode_batch_merges_same_season_up_to_cap_and_preserves_other_events() {
        let seen = DashMap::new();
        let start = Instant::now();
        let (tx, mut rx) = mpsc::channel(128);
        let mut pending = VecDeque::new();

        // First episode starts the batch.
        let mut first_plan = episode_plan(1, 1, 100, 1, 1);
        assert!(admit(
            &seen,
            first_plan.check_key,
            &first_plan.record_keys,
            false,
            start
        ));

        // Enqueue a burst: duplicate ep 2, interleaved movie, season 2 ep, other series ep,
        // and 64 more episodes of (series=100, season=1).
        let movie = PosterizarrDispatchEvent {
            item_id: 9001,
            entity_id: 9001,
            library_id: 1,
            item_type: "Movie".into(),
            force: false,
        };
        let s2_ep = episode_event(8001, 1);
        let other_series_ep = episode_event(7001, 1);
        tx.send(episode_event(2, 1)).await.unwrap();
        tx.send(episode_event(2, 1)).await.unwrap(); // duplicate within same burst
        tx.send(movie.clone()).await.unwrap();
        tx.send(s2_ep.clone()).await.unwrap();
        tx.send(other_series_ep.clone()).await.unwrap();
        for ep in 3..=65 {
            tx.send(episode_event(ep, 1)).await.unwrap();
        }

        let resolve = |ev: PosterizarrDispatchEvent| async move {
            match ev.item_id {
                8001 => Ok(episode_plan(8001, 1, 100, 2, 1)),
                7001 => Ok(episode_plan(7001, 1, 200, 1, 1)),
                id => Ok(episode_plan(id, 1, 100, 1, id as i32)),
            }
        };

        let unavailable = collect_episode_batch(
            &mut first_plan,
            &mut pending,
            &mut rx,
            &seen,
            start,
            resolve,
        )
        .await;
        assert!(unavailable.is_empty());

        // Batch 1 is capped at 50 unique episodes (1..=50).
        let batch1: Vec<i64> = first_plan.body["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|ep| ep["episodeNumber"].as_i64().unwrap())
            .collect();
        assert_eq!(batch1, (1..=50).collect::<Vec<_>>());

        // Non-matching events remain preserved in FIFO order in `pending`.
        let deferred_ids: Vec<i64> = pending.iter().map(|ev| ev.item_id).collect();
        assert_eq!(deferred_ids, vec![9001, 8001, 7001]);

        // Remaining 15 episodes (51..=65) stay queued in `rx` and coalesce cleanly into batch 2.
        pending.clear();
        let next = rx.try_recv().unwrap();
        assert_eq!(next.item_id, 51);
        let mut second_plan = episode_plan(51, 1, 100, 1, 51);
        assert!(admit(
            &seen,
            second_plan.check_key,
            &second_plan.record_keys,
            false,
            start
        ));
        let unavailable2 = collect_episode_batch(
            &mut second_plan,
            &mut pending,
            &mut rx,
            &seen,
            start,
            resolve,
        )
        .await;
        assert!(unavailable2.is_empty());
        let batch2: Vec<i64> = second_plan.body["episodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|ep| ep["episodeNumber"].as_i64().unwrap())
            .collect();
        assert_eq!(batch2, (51..=65).collect::<Vec<_>>());
        assert!(rx.try_recv().is_err());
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

    #[tokio::test]
    async fn retryable_dispatch_failure_rolls_back_seen_entries_including_batched_episodes() {
        let seen = DashMap::new();
        let start = Instant::now();
        let (tx, mut rx) = mpsc::channel(16);
        let mut pending = VecDeque::new();

        let mut plan = episode_plan(1, 1, 100, 1, 1);
        assert!(admit(
            &seen,
            plan.check_key,
            &plan.record_keys,
            false,
            start
        ));
        tx.send(episode_event(2, 1)).await.unwrap();

        let _ = collect_episode_batch(
            &mut plan,
            &mut pending,
            &mut rx,
            &seen,
            start,
            |ev| async move { Ok(episode_plan(ev.item_id, 1, 100, 1, ev.item_id as i32)) },
        )
        .await;

        let s1 = DispatchKey::Season {
            series_entity_id: 100,
            season: 1,
        };
        let e1 = DispatchKey::Episode {
            series_entity_id: 100,
            season: 1,
            episode: 1,
        };
        let e2 = DispatchKey::Episode {
            series_entity_id: 100,
            season: 1,
            episode: 2,
        };
        assert!(seen.contains_key(&s1));
        assert!(seen.contains_key(&e1));
        assert!(seen.contains_key(&e2));

        // Simulate a transient 5xx / network error rolling back admitted keys.
        rollback_admitted(&seen, &plan.record_keys, start);
        assert!(
            admit(&seen, e1, &[s1, e1], false, start + Duration::from_secs(5)),
            "episode 1 retry within 120s must not be swallowed after 5xx/network failure"
        );
        assert!(
            admit(&seen, e2, &[s1, e2], false, start + Duration::from_secs(5)),
            "batched episode 2 retry within 120s must not be swallowed after 5xx/network failure"
        );
    }
}
