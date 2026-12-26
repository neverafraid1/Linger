//! Resolve local episodes and match provider IDs against ranked remote snapshots.
use chrono::{DateTime, Utc};
use emby_db::repo::scrobble::{
    RemoteResumeUpdate, RemoteUnwatchedUpdate, RemoteWatchedUpdate, ScrobbleMediaTarget,
    SyncableEpisodeRow, SyncableMovieRow,
};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::HashMap};

use super::client::{RemotePlaybackItem, RemoteWatchedEpisode, RemoteWatchedMovie};
use super::history::EpisodeHistoryEntry;
use super::media_specs::extract_trakt_media_specs;
use super::provider::{
    ExternalMediaIds, extract_episode_own_ids, resolve_episode_range_end,
    resolve_episode_series_ids,
};

pub(super) struct ResolvedEpisode {
    pub(super) show_ids: ExternalMediaIds,
    pub(super) season: i32,
    pub(super) start: i32,
    pub(super) end: i32,
    pub(super) episode_ids: Option<ExternalMediaIds>,
}

impl ResolvedEpisode {
    fn resolve(
        series_ids: Option<&Value>,
        ids: &Value,
        season: i32,
        start: i32,
        last: Option<i32>,
        path: Option<&str>,
    ) -> Option<Self> {
        let show_ids = resolve_episode_series_ids(series_ids, ids);
        if show_ids.is_empty() {
            return None;
        }
        let end = resolve_episode_range_end(season, start, last, path);
        let episode_ids = (start == end)
            .then(|| extract_episode_own_ids(ids, &show_ids))
            .filter(|ids| !ids.is_empty());
        Some(Self {
            show_ids,
            season,
            start,
            end,
            episode_ids,
        })
    }

    pub(super) fn local(row: &SyncableEpisodeRow) -> Option<Self> {
        Self::resolve(
            row.series_provider_ids.as_ref(),
            &row.episode_provider_ids,
            row.season_number?,
            row.episode_number?,
            row.episode_end_number,
            row.media_path.as_deref(),
        )
    }

    pub(super) fn target(row: &ScrobbleMediaTarget) -> Option<Self> {
        Self::resolve(
            row.series_provider_ids.as_ref(),
            &row.provider_ids,
            row.season_number?,
            row.episode_number?,
            row.episode_end_number,
            row.media_path.as_deref(),
        )
    }

    pub(super) fn history(&self, number: i32, watched_at: DateTime<Utc>) -> EpisodeHistoryEntry {
        EpisodeHistoryEntry {
            show_ids: self.show_ids.clone(),
            season: self.season,
            number,
            episode_ids: self.episode_ids.clone(),
            watched_at,
        }
    }

    fn find<'a, T, Rank: Ord>(
        &self,
        number: i32,
        index: &RemoteIndex<'a, T, Rank>,
        ids: &EpisodeIdIndex<'a, T, Rank>,
    ) -> Option<&'a T> {
        index
            .find(&self.show_ids, Some((self.season, number)))
            .or_else(|| ids.find(&self.show_ids, self.episode_ids.as_ref()?))
    }
}

#[derive(Default)]
pub(super) struct WatchedChanges {
    pub(super) watched: Vec<RemoteWatchedUpdate>,
    pub(super) unwatched: Vec<RemoteUnwatchedUpdate>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ProviderKey {
    Tmdb(u64),
    Imdb(String),
    Tvdb(u64),
}

// ExternalMediaIds::matches compares only the first provider present on
// both sides. Each key carries the presence bits of higher-priority IDs.
// Two rows may match on this key exactly when those bits are disjoint.
fn provider_keys(ids: &ExternalMediaIds) -> impl Iterator<Item = (ProviderKey, usize)> {
    let tmdb = usize::from(ids.tmdb.is_some());
    let imdb = usize::from(ids.imdb.is_some()) << 1;
    [
        ids.tmdb.map(|id| (ProviderKey::Tmdb(id), 0)),
        ids.imdb
            .as_ref()
            .map(|id| (ProviderKey::Imdb(id.to_ascii_lowercase()), tmdb)),
        ids.tvdb.map(|id| (ProviderKey::Tvdb(id), tmdb | imdb)),
    ]
    .into_iter()
    .flatten()
}

type EpisodeKey = Option<(i32, i32)>;
type Candidates = [Option<usize>; 4];

// Keep one winner per presence mask. Even a provider ID shared by the
// entire snapshot costs at most four probes, including conflicting IDs.
struct RemoteIndex<'a, T, Rank> {
    rows: &'a [T],
    winners: HashMap<(EpisodeKey, ProviderKey), Candidates>,
    rank: fn(usize, &T) -> Rank,
}

impl<'a, T, Rank: Ord> RemoteIndex<'a, T, Rank> {
    fn build(
        rows: &'a [T],
        identity: impl Fn(&T) -> Option<(&ExternalMediaIds, EpisodeKey)>,
        rank: fn(usize, &T) -> Rank,
    ) -> Self {
        let mut winners = HashMap::<_, Candidates>::new();
        for (i, row) in rows.iter().enumerate() {
            let Some((ids, episode)) = identity(row) else {
                continue;
            };
            for (key, mask) in provider_keys(ids) {
                let slot = &mut winners.entry((episode, key)).or_default()[mask];
                if slot.is_none_or(|old| rank(i, row) > rank(old, &rows[old])) {
                    *slot = Some(i);
                }
            }
        }
        Self {
            rows,
            winners,
            rank,
        }
    }

    fn find(&self, ids: &ExternalMediaIds, episode: EpisodeKey) -> Option<&'a T> {
        let rank = |i: usize| (self.rank)(i, &self.rows[i]);
        let mut best = None;
        for (key, mask) in provider_keys(ids) {
            let Some(candidates) = self.winners.get(&(episode, key)) else {
                continue;
            };
            for (other, &candidate) in candidates.iter().enumerate() {
                if mask & other == 0
                    && let Some(i) = candidate
                    && best.is_none_or(|old| rank(i) > rank(old))
                {
                    best = Some(i);
                }
            }
        }
        best.map(|i| &self.rows[i])
    }
}

fn watched_movie_index(
    rows: &[RemoteWatchedMovie],
) -> RemoteIndex<'_, RemoteWatchedMovie, Reverse<usize>> {
    RemoteIndex::build(rows, |r| Some((&r.ids, None)), |i, _| Reverse(i))
}

fn watched_episode_index(
    rows: &[RemoteWatchedEpisode],
) -> RemoteIndex<'_, RemoteWatchedEpisode, Reverse<usize>> {
    RemoteIndex::build(
        rows,
        |r| Some((&r.show_ids, Some((r.season, r.number)))),
        |i, _| Reverse(i),
    )
}

type EpisodeIdCandidates = [Option<usize>; 16];

/// Secondary fallback index keyed by `(show_provider_key, episode_provider_key)`
/// with combined 4-bit priority presence masks `((show_mask << 2) | ep_mask)`
/// so single episodes whose local season/episode numbering differs from remote
/// (e.g. TVDB/Bangumi split-cour anime vs TMDB continuous season) still match
/// unambiguously whenever both show IDs and episode own IDs match.
struct EpisodeIdIndex<'a, T, Rank> {
    rows: &'a [T],
    winners: HashMap<(ProviderKey, ProviderKey), EpisodeIdCandidates>,
    rank: fn(usize, &T) -> Rank,
}

impl<'a, T, Rank: Ord> EpisodeIdIndex<'a, T, Rank> {
    fn build(
        rows: &'a [T],
        identity: impl Fn(&T) -> Option<(&ExternalMediaIds, &ExternalMediaIds)>,
        rank: fn(usize, &T) -> Rank,
    ) -> Self {
        let mut winners = HashMap::<_, EpisodeIdCandidates>::new();
        for (i, row) in rows.iter().enumerate() {
            let Some((show_ids, ep_ids)) = identity(row) else {
                continue;
            };
            if show_ids.is_empty() || ep_ids.is_empty() {
                continue;
            }
            let ep_keys: Vec<(ProviderKey, usize)> = provider_keys(ep_ids).collect();
            for (show_key, show_mask) in provider_keys(show_ids) {
                for (ep_key, ep_mask) in &ep_keys {
                    let mask = (show_mask << 2) | *ep_mask;
                    let slot = &mut winners
                        .entry((show_key.clone(), ep_key.clone()))
                        .or_default()[mask];
                    if slot.is_none_or(|old| rank(i, row) > rank(old, &rows[old])) {
                        *slot = Some(i);
                    }
                }
            }
        }
        Self {
            rows,
            winners,
            rank,
        }
    }

    fn find(&self, show_ids: &ExternalMediaIds, ep_ids: &ExternalMediaIds) -> Option<&'a T> {
        if self.winners.is_empty() || show_ids.is_empty() || ep_ids.is_empty() {
            return None;
        }
        let rank = |i: usize| (self.rank)(i, &self.rows[i]);
        let ep_keys: Vec<(ProviderKey, usize)> = provider_keys(ep_ids).collect();
        let mut best = None;
        for (show_key, show_mask) in provider_keys(show_ids) {
            for (ep_key, ep_mask) in &ep_keys {
                let Some(candidates) = self.winners.get(&(show_key.clone(), ep_key.clone())) else {
                    continue;
                };
                let mask = (show_mask << 2) | *ep_mask;
                for (other, &candidate) in candidates.iter().enumerate() {
                    if mask & other == 0
                        && let Some(i) = candidate
                        && best.is_none_or(|old| rank(i) > rank(old))
                    {
                        best = Some(i);
                    }
                }
            }
        }
        best.map(|i| &self.rows[i])
    }
}

fn watched_episode_id_index(
    rows: &[RemoteWatchedEpisode],
) -> EpisodeIdIndex<'_, RemoteWatchedEpisode, Reverse<usize>> {
    EpisodeIdIndex::build(
        rows,
        |r| (!r.episode_ids.is_empty()).then_some((&r.show_ids, &r.episode_ids)),
        |i, _| Reverse(i),
    )
}

fn playback_episode_id_index(
    rows: &[RemotePlaybackItem],
) -> EpisodeIdIndex<'_, RemotePlaybackItem, (DateTime<Utc>, usize)> {
    EpisodeIdIndex::build(
        rows,
        |r| (!r.is_movie && !r.episode_ids.is_empty()).then_some((&r.ids, &r.episode_ids)),
        |i, r| (r.paused_at, i),
    )
}

fn collection_index(
    rows: &[ExternalMediaIds],
) -> RemoteIndex<'_, ExternalMediaIds, Reverse<usize>> {
    RemoteIndex::build(rows, |ids| Some((ids, None)), |i, _| Reverse(i))
}

// Iterator::max_by_key chose the last record on equal pause timestamps.
fn playback_index(
    rows: &[RemotePlaybackItem],
    movies: bool,
) -> RemoteIndex<'_, RemotePlaybackItem, (DateTime<Utc>, usize)> {
    RemoteIndex::build(
        rows,
        |r| {
            if r.is_movie != movies {
                return None;
            }
            let episode = if movies {
                None
            } else {
                Some((r.season?, r.number?))
            };
            Some((&r.ids, episode))
        },
        |i, r| (r.paused_at, i),
    )
}

// Consume each snapshot and release its index before the next pass or
// network request. Only the missing payloads need to survive the diff.
pub(super) fn missing_movie_history(
    local_movies: &[SyncableMovieRow],
    remote_movies: Vec<RemoteWatchedMovie>,
) -> Vec<(ExternalMediaIds, String, Option<i32>, DateTime<Utc>)> {
    let movies = watched_movie_index(&remote_movies);
    let mut missing_movies = Vec::new();
    for movie in local_movies {
        if !movie.played {
            continue;
        }
        let ids = ExternalMediaIds::from_provider_ids_json(&movie.provider_ids);
        if ids.is_empty() {
            continue;
        }
        if movies.find(&ids, None).is_some() {
            continue;
        }
        missing_movies.push((
            ids,
            movie.name.clone(),
            movie.production_year,
            movie.last_played_date.unwrap_or_else(Utc::now),
        ));
    }
    missing_movies
}

pub(super) fn missing_episode_history(
    local_episodes: &[SyncableEpisodeRow],
    remote_episodes: Vec<RemoteWatchedEpisode>,
) -> Vec<EpisodeHistoryEntry> {
    let episodes = watched_episode_index(&remote_episodes);
    let ep_id_index = watched_episode_id_index(&remote_episodes);
    let mut missing_episodes = Vec::new();
    for ep in local_episodes {
        if !ep.played {
            continue;
        }
        let Some(episode) = ResolvedEpisode::local(ep) else {
            continue;
        };
        let watched_at = ep.last_played_date.unwrap_or_else(Utc::now);
        for num in episode.start..=episode.end {
            if episode.find(num, &episodes, &ep_id_index).is_none() {
                missing_episodes.push(episode.history(num, watched_at));
            }
        }
    }
    missing_episodes
}

pub(super) fn missing_collection_movies(
    local_movies: &[SyncableMovieRow],
    remote: Vec<ExternalMediaIds>,
) -> Vec<Value> {
    let index = collection_index(&remote);
    local_movies
        .iter()
        .filter_map(|movie| {
            let ids = ExternalMediaIds::from_provider_ids_json(&movie.provider_ids);
            if ids.is_empty() || index.find(&ids, None).is_some() {
                return None;
            }
            let mut entry = json!({ "ids": ids.to_trakt_ids_json()?, "title": movie.name });
            if let Some(year) = movie.production_year {
                entry["year"] = json!(year);
            }
            let specs = extract_trakt_media_specs(&movie.media_streams, movie.width, movie.height);
            specs.apply_to_trakt_object(&mut entry);
            Some(entry)
        })
        .collect()
}

pub(super) fn missing_collection_items<'a>(
    local: impl Iterator<Item = (&'a Value, &'a str, Option<i32>)>,
    remote: Vec<ExternalMediaIds>,
) -> Vec<Value> {
    let index = collection_index(&remote);
    local
        .filter_map(|(provider_ids, name, year)| {
            let ids = ExternalMediaIds::from_provider_ids_json(provider_ids);
            if ids.is_empty() || index.find(&ids, None).is_some() {
                return None;
            }
            let mut entry = json!({ "ids": ids.to_trakt_ids_json()?, "title": name });
            if let Some(year) = year {
                entry["year"] = json!(year);
            }
            Some(entry)
        })
        .collect()
}

pub(super) fn match_watched_movies(
    local_movies: &[SyncableMovieRow],
    remote_movies: &[RemoteWatchedMovie],
    reverse: bool,
) -> WatchedChanges {
    let index = watched_movie_index(remote_movies);
    let mut changes = WatchedChanges::default();
    for local in local_movies {
        let ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if ids.is_empty() {
            continue;
        }
        if let Some(remote) = index.find(&ids, None) {
            changes.watched.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                watched_at: remote.last_watched_at,
                plays: remote.plays,
            });
        } else if reverse && local.played {
            changes.unwatched.push(RemoteUnwatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                observed_updated_at: local.playback_position_updated_at,
                observed_last_played_at: local.last_played_date,
            });
        }
    }
    changes
}

pub(super) fn match_watched_episodes(
    local_episodes: &[SyncableEpisodeRow],
    remote_episodes: &[RemoteWatchedEpisode],
    reverse: bool,
) -> WatchedChanges {
    let index = watched_episode_index(remote_episodes);
    let ep_id_index = watched_episode_id_index(remote_episodes);
    let mut changes = WatchedChanges::default();
    for local in local_episodes {
        // Strictly distinguish `Some(0)` (Specials) from `None` (unknown season).
        let Some(episode) = ResolvedEpisode::local(local) else {
            continue;
        };
        if let Some((watched_at, plays)) =
            match_episode_range_watched(&index, &ep_id_index, &episode)
        {
            changes.watched.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                watched_at,
                plays,
            });
        } else if reverse && local.played {
            changes.unwatched.push(RemoteUnwatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                observed_updated_at: local.playback_position_updated_at,
                observed_last_played_at: local.last_played_date,
            });
        }
    }
    changes
}

fn match_episode_range_watched(
    index: &RemoteIndex<'_, RemoteWatchedEpisode, Reverse<usize>>,
    ep_id_index: &EpisodeIdIndex<'_, RemoteWatchedEpisode, Reverse<usize>>,
    episode: &ResolvedEpisode,
) -> Option<(Option<DateTime<Utc>>, i32)> {
    let mut max_watched_at: Option<DateTime<Utc>> = None;
    let mut min_plays: Option<i32> = None;

    for num in episode.start..=episode.end {
        let remote = episode.find(num, index, ep_id_index)?;
        if let Some(ts) = remote.last_watched_at {
            max_watched_at = Some(match max_watched_at {
                Some(prev) => prev.max(ts),
                None => ts,
            });
        }
        min_plays = Some(match min_plays {
            Some(prev) => prev.min(remote.plays),
            None => remote.plays,
        });
    }
    Some((max_watched_at, min_plays.unwrap_or(1)))
}

/// Converts a Trakt/DuckLog playback percentage `(0.0, 100.0)` into valid
/// in-bounds ticks strictly below `runtime_ticks`, rejecting NaN/infinite,
/// zero/negative, or at/past-EOF (`>= 100%`) percentages.
fn resume_ticks_from_progress(progress: f64, runtime_ticks: i64) -> Option<i64> {
    if !progress.is_finite() || progress <= 0.0 || progress >= 100.0 || runtime_ticks <= 0 {
        return None;
    }
    let ticks = ((progress / 100.0) * runtime_ticks as f64).round() as i64;
    (ticks > 0 && ticks < runtime_ticks).then_some(ticks)
}

pub(super) fn match_resume_movies(
    local_movies: &[SyncableMovieRow],
    remote_playback: &[RemotePlaybackItem],
    watched_at_by_data_key: &HashMap<String, DateTime<Utc>>,
) -> Vec<RemoteResumeUpdate> {
    let index = playback_index(remote_playback, true);
    let mut updates = Vec::new();
    for local in local_movies {
        let Some(runtime) = local.run_time_ticks.filter(|&rt| rt > 0) else {
            continue;
        };
        let local_ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if local_ids.is_empty() {
            continue;
        }
        let Some(remote) = index.find(&local_ids, None) else {
            continue;
        };
        if watched_at_by_data_key
            .get(&local.data_key)
            .is_some_and(|watched_at| *watched_at >= remote.paused_at)
        {
            continue;
        }
        if let Some(position_ticks) = resume_ticks_from_progress(remote.progress, runtime) {
            updates.push(RemoteResumeUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                position_ticks,
                paused_at: remote.paused_at,
            });
        }
    }
    updates
}

pub(super) fn match_resume_episodes(
    local_episodes: &[SyncableEpisodeRow],
    remote_playback: &[RemotePlaybackItem],
    watched_at_by_data_key: &HashMap<String, DateTime<Utc>>,
) -> Vec<RemoteResumeUpdate> {
    let index = playback_index(remote_playback, false);
    let ep_id_index = playback_episode_id_index(remote_playback);
    let mut updates = Vec::new();
    for local in local_episodes {
        let Some(runtime) = local.run_time_ticks.filter(|&rt| rt > 0) else {
            continue;
        };
        let Some(episode) = ResolvedEpisode::local(local) else {
            continue;
        };
        let remote = episode.find(episode.start, &index, &ep_id_index);
        let Some(remote) = remote else {
            continue;
        };
        if watched_at_by_data_key
            .get(&local.data_key)
            .is_some_and(|watched_at| *watched_at >= remote.paused_at)
        {
            continue;
        }
        if let Some(position_ticks) = resume_ticks_from_progress(remote.progress, runtime) {
            updates.push(RemoteResumeUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                position_ticks,
                paused_at: remote.paused_at,
            });
        }
    }
    updates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_matches_agree_with_provider_priority_and_snapshot_order() {
        let mut combinations = Vec::new();
        for tmdb in [None, Some(1), Some(2)] {
            for imdb in [None, Some("tt1"), Some("TT1"), Some("tt2")] {
                for tvdb in [None, Some(1), Some(2)] {
                    combinations.push(ExternalMediaIds {
                        tmdb,
                        imdb: imdb.map(str::to_owned),
                        tvdb,
                    });
                }
            }
        }
        // Include single-row snapshots for explicit conflicts and larger
        // snapshots where an earlier fallback beats a later TMDB match.
        for size in [1, 5, combinations.len()] {
            for rows in combinations.windows(size) {
                let index = collection_index(rows);
                for local in &combinations {
                    let expected = rows.iter().find(|remote| local.matches(remote));
                    assert_eq!(index.find(local, None), expected, "{local:?} vs {rows:?}");
                }
            }
        }
    }

    #[test]
    fn playback_lookup_uses_latest_pause_then_last_tie_within_episode() {
        let now = Utc::now();
        let ids = ExternalMediaIds::from_provider_ids_json(&json!({"tmdb":1, "imdb":"tt1"}));
        let row = |provider_ids, number, progress, paused_at| RemotePlaybackItem {
            is_movie: false,
            ids: ExternalMediaIds::from_provider_ids_json(&provider_ids),
            season: Some(0),
            number: Some(number),
            episode_ids: ExternalMediaIds::default(),
            progress,
            paused_at,
        };
        let rows = [
            row(json!({"tmdb":1}), 1, 10.0, now),
            row(json!({"imdb":"TT1"}), 1, 20.0, now),
            row(json!({"tmdb":1}), 1, 30.0, now - chrono::Duration::days(1)),
            row(json!({"tmdb":2, "imdb":"tt1"}), 1, 40.0, now),
            row(json!({"tmdb":1}), 2, 50.0, now),
        ];
        let index = playback_index(&rows, false);
        assert_eq!(index.find(&ids, Some((0, 1))).unwrap().progress, 20.0);
        assert_eq!(index.find(&ids, Some((0, 2))).unwrap().progress, 50.0);
        assert!(index.find(&ids, Some((1, 1))).is_none());
        assert!(playback_index(&rows, true).find(&ids, None).is_none());
    }

    #[test]
    fn movie_matches_preserve_snapshot_identity_and_reverse_observations() {
        let now = Utc::now();
        let local = SyncableMovieRow {
            version_id: 101,
            library_id: 10,
            data_key: "movie:tmdb:101".into(),
            name: "Movie".into(),
            production_year: None,
            provider_ids: json!({"Tmdb":"101"}),
            width: None,
            height: None,
            media_streams: json!([]),
            run_time_ticks: None,
            played: true,
            play_count: 1,
            last_played_date: Some(now - chrono::Duration::days(1)),
            playback_position_ticks: 0,
            playback_position_updated_at: Some(now),
        };
        let movies = std::slice::from_ref(&local);
        assert!(
            match_watched_movies(movies, &[], false)
                .unwatched
                .is_empty()
        );
        let changes = match_watched_movies(movies, &[], true);
        let candidate = &changes.unwatched[0];
        assert_eq!(candidate.expected_user_data_key, local.data_key);
        assert_eq!(
            candidate.observed_updated_at,
            local.playback_position_updated_at
        );
        assert_eq!(candidate.observed_last_played_at, local.last_played_date);

        let remote = RemoteWatchedMovie {
            ids: ExternalMediaIds::from_provider_ids_json(&local.provider_ids),
            plays: 2,
            last_watched_at: None,
        };
        let changes = match_watched_movies(movies, &[remote], true);
        assert!(changes.unwatched.is_empty());
        assert_eq!(changes.watched[0].expected_user_data_key, local.data_key);
        assert_eq!(changes.watched[0].watched_at, None);
    }

    #[test]
    fn episode_matching_preserves_season_zero_specials_and_ignores_missing_season() {
        let ep_special = SyncableEpisodeRow {
            version_id: 100,
            library_id: 10,
            data_key: "ep:special".into(),
            name: "Special".into(),
            season_number: Some(0),
            episode_number: Some(1),
            episode_end_number: None,
            media_path: None,
            series_name: Some("Show".into()),
            series_year: Some(2020),
            series_provider_ids: Some(json!({"Tmdb": "1396"})),
            episode_provider_ids: json!({}),
            run_time_ticks: Some(1000),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let ep_missing_season = SyncableEpisodeRow {
            version_id: 101,
            data_key: "ep:missing".into(),
            season_number: None,
            ..ep_special.clone()
        };
        let remote = vec![RemoteWatchedEpisode {
            show_ids: ExternalMediaIds {
                tmdb: Some(1396),
                imdb: None,
                tvdb: None,
            },
            season: 0,
            number: 1,
            episode_ids: ExternalMediaIds::default(),
            plays: 1,
            last_watched_at: None,
        }];
        let changes =
            match_watched_episodes(&[ep_special.clone(), ep_missing_season], &remote, true);
        assert_eq!(changes.watched.len(), 1);
        assert_eq!(changes.watched[0].version_id, ep_special.version_id);
        assert_eq!(changes.watched[0].expected_user_data_key, "ep:special");
        assert_eq!(changes.watched[0].watched_at, None);
        assert!(changes.unwatched.is_empty());
    }

    #[test]
    fn resume_matching_rejects_nan_negative_and_at_or_above_100_percent_progress() {
        let runtime = 100_000_000_000_i64;
        let mk_movie = |tmdb: i64| SyncableMovieRow {
            version_id: tmdb,
            library_id: 10,
            data_key: format!("movie:tmdb:{tmdb}"),
            name: format!("Movie {tmdb}"),
            production_year: Some(2024),
            provider_ids: json!({ "Tmdb": tmdb.to_string() }),
            width: None,
            height: None,
            media_streams: json!([]),
            run_time_ticks: Some(runtime),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let movies = vec![
            mk_movie(101),
            mk_movie(102),
            mk_movie(103),
            mk_movie(104),
            mk_movie(105),
            mk_movie(106),
        ];
        let now = Utc::now();
        let remote = vec![
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(101),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: 100.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(102),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: 125.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(103),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: f64::NAN,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(104),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: -10.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(105),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: 0.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(106),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                episode_ids: ExternalMediaIds::default(),
                progress: 42.5,
                paused_at: now,
            },
        ];

        let updates = match_resume_movies(&movies, &remote, &HashMap::new());
        assert_eq!(
            updates.len(),
            1,
            "only valid (0, 100) progress should produce a resume update; got {updates:?}"
        );
        assert_eq!(updates[0].version_id, movies[5].version_id);
        assert_eq!(updates[0].expected_user_data_key, movies[5].data_key);
        assert_eq!(updates[0].position_ticks, 42_500_000_000);
    }

    #[test]
    fn multi_episode_pull_requires_all_episodes_watched_and_export_pushes_only_missing_half() {
        let t1 = Utc::now() - chrono::Duration::hours(2);
        let t2 = Utc::now() - chrono::Duration::hours(1);
        let combined = SyncableEpisodeRow {
            version_id: 200,
            library_id: 10,
            data_key: "ep:combined:s1e1-2".into(),
            name: "Pilot Parts 1 & 2".into(),
            season_number: Some(1),
            episode_number: Some(1),
            episode_end_number: None,
            media_path: Some("/media/Show/Show.S01E01-E02.mkv".into()),
            series_name: Some("Show".into()),
            series_year: Some(2024),
            series_provider_ids: Some(json!({ "Tmdb": "1396" })),
            episode_provider_ids: json!({ "Tmdb": "62085" }),
            run_time_ticks: Some(60_000_000_000),
            played: true,
            play_count: 1,
            last_played_date: Some(t2),
            playback_position_ticks: 0,
            playback_position_updated_at: Some(t2),
        };
        let show_ids = ExternalMediaIds {
            tmdb: Some(1396),
            imdb: None,
            tvdb: None,
        };

        // Only E01 watched remotely -> Pull MUST NOT mark combined E01-E02 played,
        // and reverse=true unmarks local played state; Export pushes ONLY missing E02!
        let only_e1 = vec![RemoteWatchedEpisode {
            show_ids: show_ids.clone(),
            season: 1,
            number: 1,
            episode_ids: ExternalMediaIds::default(),
            plays: 3,
            last_watched_at: Some(t1),
        }];
        let partial_pull = match_watched_episodes(std::slice::from_ref(&combined), &only_e1, true);
        assert!(partial_pull.watched.is_empty());
        assert_eq!(partial_pull.unwatched.len(), 1);

        let missing = missing_episode_history(std::slice::from_ref(&combined), only_e1.clone());
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].season, 1);
        assert_eq!(missing[0].number, 2);
        assert!(
            missing[0].episode_ids.is_none(),
            "multi-episode expansion must not attach E01's episode_ids onto E02"
        );

        // Both E01 and E02 watched remotely -> Pull marks played with max(watched_at) & min(plays).
        let both = vec![
            only_e1[0].clone(),
            RemoteWatchedEpisode {
                show_ids,
                season: 1,
                number: 2,
                episode_ids: ExternalMediaIds::default(),
                plays: 2,
                last_watched_at: Some(t2),
            },
        ];
        let full_pull = match_watched_episodes(std::slice::from_ref(&combined), &both, true);
        assert!(full_pull.unwatched.is_empty());
        assert_eq!(full_pull.watched.len(), 1);
        assert_eq!(full_pull.watched[0].watched_at, Some(t2));
        assert_eq!(full_pull.watched[0].plays, 2);
        assert!(missing_episode_history(std::slice::from_ref(&combined), both).is_empty());
    }

    #[test]
    fn episode_id_fallback_matches_differing_anime_season_numbering_on_watched_and_resume() {
        let now = Utc::now();
        // Locally scraped as Season 2 Episode 1 (TVDB/Bangumi cour split) with episode TVDB ID 1012345.
        let anime_ep = SyncableEpisodeRow {
            version_id: 300,
            library_id: 10,
            data_key: "ep:anime:s2e1".into(),
            name: "Cour 2 Ep 1".into(),
            season_number: Some(2),
            episode_number: Some(1),
            episode_end_number: None,
            media_path: Some("/media/Frieren/Season 2/Frieren.S02E01.mkv".into()),
            series_name: Some("Frieren".into()),
            series_year: Some(2023),
            series_provider_ids: Some(json!({ "Tmdb": "209867", "Tvdb": "424536" })),
            episode_provider_ids: json!({ "Tvdb": "1012345" }),
            run_time_ticks: Some(24_000_000_000),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let remote_show_ids = ExternalMediaIds {
            tmdb: Some(209867),
            imdb: None,
            tvdb: Some(424536),
        };
        let remote_ep_ids = ExternalMediaIds {
            tmdb: Some(4888888),
            imdb: None,
            tvdb: Some(1012345),
        };

        // Remotely on Trakt it is Season 1 Episode 17!
        let remote_watched = vec![RemoteWatchedEpisode {
            show_ids: remote_show_ids.clone(),
            season: 1,
            number: 17,
            episode_ids: remote_ep_ids.clone(),
            plays: 1,
            last_watched_at: Some(now),
        }];
        let watched_changes =
            match_watched_episodes(std::slice::from_ref(&anime_ep), &remote_watched, false);
        assert_eq!(watched_changes.watched.len(), 1);
        assert_eq!(watched_changes.watched[0].version_id, 300);

        let remote_resume = vec![RemotePlaybackItem {
            is_movie: false,
            ids: remote_show_ids,
            season: Some(1),
            number: Some(17),
            episode_ids: remote_ep_ids,
            progress: 50.0,
            paused_at: now,
        }];
        let resume_updates = match_resume_episodes(
            std::slice::from_ref(&anime_ep),
            &remote_resume,
            &HashMap::new(),
        );
        assert_eq!(resume_updates.len(), 1);
        assert_eq!(resume_updates[0].version_id, 300);
        assert_eq!(resume_updates[0].position_ticks, 12_000_000_000);
    }

    #[test]
    fn missing_collection_movies_attaches_trakt_technical_media_specs() {
        let movie = SyncableMovieRow {
            version_id: 400,
            library_id: 10,
            data_key: "movie:tmdb:438631".into(),
            name: "Dune".into(),
            production_year: Some(2021),
            provider_ids: json!({ "Tmdb": "438631" }),
            width: Some(3840),
            height: Some(1600),
            media_streams: json!([
                {
                    "Type": "Video",
                    "Width": 3840,
                    "Height": 1600,
                    "ExtendedVideoType": "DolbyVision"
                },
                {
                    "Type": "Audio",
                    "Codec": "truehd",
                    "Profile": "Dolby TrueHD + Dolby Atmos",
                    "Channels": 8,
                    "IsDefault": true
                }
            ]),
            run_time_ticks: Some(90_000_000_000),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let col = missing_collection_movies(&[movie], Vec::new());
        assert_eq!(col.len(), 1);
        assert_eq!(col[0]["media_type"], "digital");
        assert_eq!(col[0]["resolution"], "uhd_4k");
        assert_eq!(col[0]["hdr"], "dolby_vision");
        assert_eq!(col[0]["audio"], "dolby_atmos");
        assert_eq!(col[0]["audio_channels"], "7.1");
    }
}
