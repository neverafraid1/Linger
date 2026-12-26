//! Validate paginated snapshots and normalize Trakt-compatible responses.
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;

use super::client::{
    MAX_SYNC_PAGES, RemoteWatchedEpisode, RemoteWatchedMovie, SYNC_PAGE_LIMIT, ScrobbleClientError,
    SyncWriteCounts, WatchedSnapshot,
};
use super::provider::{ExternalMediaIds, parse_remote_ids};

pub(super) fn saved_validator<'a>(
    etags: Option<&'a serde_json::Map<String, Value>>,
    path: &str,
) -> Option<&'a str> {
    etags?.get(path)?.as_str().filter(|s| !s.trim().is_empty())
}

#[derive(Default)]
pub(super) struct Pagination {
    pub(super) pages: Option<u32>,
    items: Option<u32>,
    limit: Option<u32>,
}

impl Pagination {
    pub(super) fn observe(
        &mut self,
        page: u32,
        headers: &reqwest::header::HeaderMap,
    ) -> Result<(), ScrobbleClientError> {
        let read = |name: &str| -> Result<Option<u32>, ScrobbleClientError> {
            let Some(value) = headers.get(name) else {
                return Ok(None);
            };
            value
                .to_str()
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .map(Some)
                .ok_or_else(|| ScrobbleClientError::IncompleteSnapshot(format!("无效的 {name}")))
        };
        let actual = read("x-pagination-page")?;
        let pages = read("x-pagination-page-count")?;
        let items = read("x-pagination-item-count")?;
        if actual.is_some_and(|actual| actual != page)
            || pages.is_some_and(|count| count.max(1) < page || count > MAX_SYNC_PAGES)
            || self.pages.zip(pages).is_some_and(|(a, b)| a != b)
            || self.items.zip(items).is_some_and(|(a, b)| a != b)
        {
            return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                "第 {page} 页分页信息不一致"
            )));
        }
        self.pages = self.pages.or(pages);
        self.items = self.items.or(items);
        self.limit = headers
            .get("x-pagination-limit")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|n| *n > 0);
        Ok(())
    }

    pub(super) fn has_more(&self, page: u32, page_len: usize, received: usize) -> bool {
        match (self.pages, self.items) {
            (Some(total), _) => page < total,
            (None, Some(total)) => page_len > 0 && received < total as usize,
            (None, None) => page_len >= self.limit.unwrap_or(SYNC_PAGE_LIMIT) as usize,
        }
    }

    pub(super) fn validate_total(&self, received: usize) -> Result<(), ScrobbleClientError> {
        if self.items.is_some_and(|total| total as usize != received)
            || (self.pages == Some(0) && received != 0)
        {
            return Err(ScrobbleClientError::IncompleteSnapshot(format!(
                "分页条目总数不一致，实际 {received}"
            )));
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq, Hash)]
enum WatchedId {
    Tmdb(u64),
    Imdb(String),
    Tvdb(u64),
}

// Track every supported alias across the concatenated pages. The same
// record can return with additional or missing IDs after a page boundary moves.
fn watched_ids(ids: &ExternalMediaIds) -> impl Iterator<Item = WatchedId> {
    [
        ids.tmdb.map(WatchedId::Tmdb),
        ids.imdb
            .as_ref()
            .map(|id| WatchedId::Imdb(id.to_ascii_lowercase())),
        ids.tvdb.map(WatchedId::Tvdb),
    ]
    .into_iter()
    .flatten()
}

fn watch_details(item: &Value, complete: &mut bool) -> (i32, Option<DateTime<Utc>>) {
    let plays = match item.get("plays") {
        None => Some(1),
        Some(value) => value.as_i64().and_then(|n| i32::try_from(n).ok()),
    };
    let timestamp = item.get("last_watched_at").filter(|v| !v.is_null());
    let watched_at = timestamp
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    if plays.is_none_or(|n| n <= 0) || (timestamp.is_some() && watched_at.is_none()) {
        *complete = false;
    }
    (plays.unwrap_or(1).max(1), watched_at)
}

pub(super) fn parse_watched_movies(rows: Vec<Value>) -> WatchedSnapshot<RemoteWatchedMovie> {
    let mut complete = true;
    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let ids = parse_remote_ids(row.pointer("/movie/ids"));
        if ids.is_empty() {
            complete = false;
            continue;
        }
        complete &= watched_ids(&ids).all(|id| seen.insert(id));
        let (plays, last_watched_at) = watch_details(&row, &mut complete);
        items.push(RemoteWatchedMovie {
            ids,
            plays,
            last_watched_at,
        });
    }
    WatchedSnapshot {
        records: items,
        complete,
    }
}

fn watched_number(entry: &Value) -> Option<i32> {
    i32::try_from(entry.get("number")?.as_u64()?).ok()
}

pub(super) fn parse_watched_shows(rows: Vec<Value>) -> WatchedSnapshot<RemoteWatchedEpisode> {
    let mut complete = true;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for row in rows {
        let show_ids = parse_remote_ids(row.pointer("/show/ids"));
        let seasons = row.get("seasons").and_then(Value::as_array);
        let Some(seasons) = seasons.filter(|s| !s.is_empty() && !show_ids.is_empty()) else {
            complete = false;
            continue;
        };
        for season in seasons {
            let episodes = season.get("episodes").and_then(Value::as_array);
            let Some((season, episodes)) =
                watched_number(season).zip(episodes.filter(|eps| !eps.is_empty()))
            else {
                complete = false;
                continue;
            };
            for ep in episodes {
                let Some(number) = watched_number(ep) else {
                    complete = false;
                    continue;
                };
                // A show may span pages, but each episode must be distinct.
                complete &= watched_ids(&show_ids).all(|id| seen.insert((id, season, number)));
                let (plays, last_watched_at) = watch_details(ep, &mut complete);
                let episode_ids = parse_remote_ids(ep.get("ids"));
                items.push(RemoteWatchedEpisode {
                    show_ids: show_ids.clone(),
                    season,
                    number,
                    episode_ids,
                    plays,
                    last_watched_at,
                });
            }
        }
    }
    WatchedSnapshot {
        records: items,
        complete,
    }
}

pub(super) fn build_paginated_path(
    base_path: &str,
    extra_query: Option<&str>,
    page: u32,
    limit: u32,
) -> String {
    match extra_query.filter(|q| !q.is_empty()) {
        Some(extra) => format!("{base_path}?{extra}&page={page}&limit={limit}"),
        None => format!("{base_path}?page={page}&limit={limit}"),
    }
}

pub(super) fn extract_nested_str(val: &Value, path: &[&str]) -> Option<String> {
    let mut current = val;
    for key in path {
        current = current.get(*key)?;
    }
    current
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub(super) fn parse_sync_write_counts(text: &str) -> SyncWriteCounts {
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return SyncWriteCounts::default();
    };
    let count_num = |obj: &str, field: &str| -> u64 {
        val.get(obj)
            .and_then(|o| o.get(field))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let count_arr = |field: &str| -> u64 {
        val.get("not_found")
            .and_then(|o| o.get(field))
            .and_then(Value::as_array)
            .map(|a| a.len() as u64)
            .unwrap_or(0)
    };
    SyncWriteCounts {
        added_movies: count_num("added", "movies"),
        added_shows: count_num("added", "shows"),
        added_episodes: count_num("added", "episodes"),
        deleted_movies: count_num("deleted", "movies"),
        deleted_episodes: count_num("deleted", "episodes"),
        not_found_movies: count_arr("movies"),
        not_found_shows: count_arr("shows"),
        not_found_episodes: count_arr("episodes"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pagination_retains_advertised_totals_and_rejects_inconsistent_pages() {
        let mut pagination = Pagination::default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-pagination-page-count", "3".parse().unwrap());
        headers.insert("x-pagination-item-count", "5".parse().unwrap());
        pagination.observe(1, &headers).unwrap();
        headers.clear();
        pagination.observe(2, &headers).unwrap();
        assert!(pagination.has_more(2, 1, 3));
        assert!(!pagination.has_more(3, 2, 5));
        assert!(pagination.validate_total(4).is_err());
        assert!(pagination.validate_total(5).is_ok());
        headers.insert("x-pagination-page-count", "2".parse().unwrap());
        assert!(pagination.observe(2, &headers).is_err());
        headers.clear();
        headers.insert("x-pagination-item-count", "4".parse().unwrap());
        assert!(pagination.observe(3, &headers).is_err());
    }

    #[test]
    fn pagination_uses_the_positive_response_limit_when_totals_are_missing() {
        let mut pagination = Pagination::default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-pagination-limit", "50".parse().unwrap());
        pagination.observe(1, &headers).unwrap();
        assert!(pagination.has_more(1, 50, 50));
        assert!(!pagination.has_more(1, 49, 49));
        headers.insert("x-pagination-limit", "0".parse().unwrap());
        pagination.observe(2, &headers).unwrap();
        assert!(!pagination.has_more(2, 50, 100));
        headers.clear();
        pagination.observe(3, &headers).unwrap();
        assert!(pagination.has_more(3, SYNC_PAGE_LIMIT as usize, 200));
    }

    #[test]
    fn watched_aliases_detect_overlap_without_conflating_distinct_episodes() {
        let movies = parse_watched_movies(vec![
            json!({"movie":{"ids":{"tmdb":1, "imdb":"tt123"}}}),
            json!({"movie":{"ids":{"imdb":"TT123"}}}),
        ]);
        assert!(!movies.complete);
        let episode = |season: i32| {
            json!({
                "show":{"ids":{"tvdb":42}},
                "seasons":[{"number":season, "episodes":[{"number":1}]}]
            })
        };
        assert!(parse_watched_shows(vec![episode(0), episode(1)]).complete);
        assert!(!parse_watched_shows(vec![episode(1), episode(1)]).complete);
    }

    #[test]
    fn watched_parsing_keeps_undated_matches_and_flags_unrecognized_entries() {
        let movies = parse_watched_movies(vec![
            json!({"movie":{"ids":{"tmdb":1}}}),
            json!({"movie":{"ids":{"tmdb":2}}, "last_watched_at":"invalid"}),
            json!({"movie":{"ids":{"trakt":3}}}),
        ]);
        assert!(!movies.complete);
        assert_eq!(movies.records.len(), 2);
        assert!(movies.records.iter().all(|m| m.last_watched_at.is_none()));

        let shows = parse_watched_shows(vec![json!({
            "show":{"ids":{"tmdb":4}},
            "seasons":[{"number":0,"episodes":[
                {"number":1},
                {"number":2,"last_watched_at":17},
                {"number":3,"last_watched_at":"2026-01-01T00:00:00Z"},
                {"number":4294967297_u64},
                {}
            ]}]
        })]);
        assert!(!shows.complete);
        assert_eq!(shows.records.len(), 3);
        assert_eq!(shows.records[0].last_watched_at, None);
        assert_eq!(shows.records[1].last_watched_at, None);
        assert_eq!(
            shows.records[2].last_watched_at.unwrap().timestamp(),
            1_767_225_600
        );

        let unknown_show = parse_watched_shows(vec![json!({
            "show":{"ids":{"trakt":99}},
            "seasons":[{"number":1,"episodes":[{"number":1}]}]
        })]);
        assert!(!unknown_show.complete);
        assert!(unknown_show.records.is_empty());
    }
}
