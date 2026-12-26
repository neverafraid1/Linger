use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use super::provider::ExternalMediaIds;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeHistoryEntry {
    pub show_ids: ExternalMediaIds,
    pub season: i32,
    pub number: i32,
    pub episode_ids: Option<ExternalMediaIds>,
    pub watched_at: DateTime<Utc>,
}
/// Groups movies and episodes into Trakt/DuckLog `/sync/history` (or `/remove`)
/// payload chunks of at most `chunk_size` logical items per request.
pub fn build_history_payload_chunks(
    movies: &[(ExternalMediaIds, String, Option<i32>, DateTime<Utc>)],
    episodes: &[EpisodeHistoryEntry],
    include_watched_at: bool,
    chunk_size: usize,
) -> Vec<Value> {
    let chunk_size = chunk_size.max(1);
    let mut payloads = Vec::new();

    for movie_chunk in movies.chunks(chunk_size) {
        let arr: Vec<Value> = movie_chunk
            .iter()
            .filter_map(|(ids, title, year, at)| {
                let ids_json = ids.to_trakt_ids_json()?;
                let mut obj = json!({ "ids": ids_json, "title": title });
                if let Some(y) = year {
                    obj["year"] = json!(y);
                }
                if include_watched_at {
                    obj["watched_at"] =
                        json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                }
                Some(obj)
            })
            .collect();
        if !arr.is_empty() {
            payloads.push(json!({ "movies": arr }));
        }
    }

    for ep_chunk in episodes.chunks(chunk_size) {
        let shows = group_episodes_for_trakt(ep_chunk, include_watched_at);
        if !shows.is_empty() {
            payloads.push(json!({ "shows": shows }));
        }
    }

    payloads
}

pub fn group_episodes_for_trakt(
    episodes: &[EpisodeHistoryEntry],
    include_watched_at: bool,
) -> Vec<Value> {
    // Group by canonical show key -> season -> episode list.
    #[allow(clippy::type_complexity)]
    let mut grouped: BTreeMap<
        String,
        (
            ExternalMediaIds,
            BTreeMap<i32, Vec<(i32, Option<ExternalMediaIds>, DateTime<Utc>)>>,
        ),
    > = BTreeMap::new();
    for entry in episodes {
        let Some(key) = canonical_ids_group_key(&entry.show_ids) else {
            continue;
        };
        let show_entry = grouped
            .entry(key)
            .or_insert_with(|| (entry.show_ids.clone(), BTreeMap::new()));
        show_entry.1.entry(entry.season).or_default().push((
            entry.number,
            entry.episode_ids.clone(),
            entry.watched_at,
        ));
    }

    let mut shows = Vec::with_capacity(grouped.len());
    for (_, (ids, seasons_map)) in grouped {
        let Some(ids_json) = ids.to_trakt_ids_json() else {
            continue;
        };
        let mut seasons_arr = Vec::with_capacity(seasons_map.len());
        for (season_num, eps) in seasons_map {
            let eps_arr: Vec<Value> = eps
                .into_iter()
                .map(|(num, ep_ids, at)| {
                    let mut ep_obj = json!({ "number": num });
                    if let Some(ep_ids_json) = ep_ids
                        .as_ref()
                        .and_then(ExternalMediaIds::to_trakt_ids_json)
                    {
                        ep_obj["ids"] = ep_ids_json;
                    }
                    if include_watched_at {
                        ep_obj["watched_at"] =
                            json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                    }
                    ep_obj
                })
                .collect();
            seasons_arr.push(json!({
                "number": season_num,
                "episodes": eps_arr,
            }));
        }
        shows.push(json!({
            "ids": ids_json,
            "seasons": seasons_arr,
        }));
    }
    shows
}

fn canonical_ids_group_key(ids: &ExternalMediaIds) -> Option<String> {
    if let Some(tmdb) = ids.tmdb {
        return Some(format!("tmdb:{tmdb}"));
    }
    if let Some(imdb) = ids.imdb.as_deref() {
        return Some(format!("imdb:{}", imdb.to_ascii_lowercase()));
    }
    ids.tvdb.map(|tvdb| format!("tvdb:{tvdb}"))
}
