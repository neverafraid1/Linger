//! External list (MDBList public JSON, TMDB List & Trakt public lists/charts)
//! normalization, parsing, Chinese metadata enrichment, and synchronization engine.

mod http;
pub use http::*;
mod trakt;
pub use trakt::*;
mod tmdb;
pub use tmdb::*;
mod mdblist;
pub use mdblist::*;
mod sync;
pub use sync::*;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::Utc;
use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::{AppError, AppResult};
use emby_core::state::{AppState, non_empty_config_value};
use emby_db::models::{ExternalListItemRow, ExternalListRow};
use emby_db::repo::VisibilityPolicy;
use emby_db::repo::external_lists::{self, UpsertExternalListItem};
use futures_util::{StreamExt, stream};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tracing::{debug, info, warn};

use crate::http_client::ProxyHttpClientCache;

const DEFAULT_TMDB_API_BASE: &str = "https://api.themoviedb.org";
const OFFICIAL_TMDB_API_HOST: &str = "api.themoviedb.org";
const TMDB_POSTER_BASE: &str = "https://image.tmdb.org/t/p/w500";
const TMDB_BACKDROP_BASE: &str = "https://image.tmdb.org/t/p/w1280";
const MAX_EXTERNAL_LIST_ITEMS: usize = 500;
const MAX_TMDB_LIST_PAGES: i32 = 25;
const TRAKT_PAGE_LIMIT: usize = 100;
const MAX_TRAKT_PAGES: u32 = 5;
const MISSING_TRAKT_CLIENT_ID_ERROR: &str =
    "未配置 Trakt Client ID，请先在「扩展 → 观影同步 → Trakt」中填写 Client ID";
const MAX_TMDB_ENRICH_PER_SYNC: usize = 60;
const TMDB_ENRICH_CONCURRENCY: usize = 4;
const HTTP_TIMEOUT_SECS: u64 = 30;
const MAX_EXTERNAL_LIST_REDIRECTS: usize = 5;
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_MESSAGE_CHARS: usize = 1_000;
const MIN_VALID_YEAR: i32 = 1870;
const MAX_VALID_YEAR: i32 = 2150;

static EXTERNAL_LIST_HTTP_CLIENT: OnceLock<ProxyHttpClientCache> = OnceLock::new();
static EXTERNAL_LIST_SYNC_LOCKS: OnceLock<KeyedAsyncLocks<i64>> = OnceLock::new();

fn sync_lock_for_list(list_id: i64) -> Arc<AsyncMutex<()>> {
    EXTERNAL_LIST_SYNC_LOCKS
        .get_or_init(KeyedAsyncLocks::default)
        .lock_for(list_id)
}

/// Acquire the per-list mutex serializing CRUD updates/deletions against
/// in-flight background or manual external-list synchronizations.
pub async fn lock_external_list_sync(list_id: i64) -> tokio::sync::OwnedMutexGuard<()> {
    sync_lock_for_list(list_id).lock_owned().await
}

fn is_cancelled(cancel_rx: Option<&watch::Receiver<bool>>) -> bool {
    cancel_rx.is_some_and(|rx| *rx.borrow())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalListPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub provider: &'static str,
    pub source_url: &'static str,
    pub source_list_id: &'static str,
    pub collection_type: &'static str,
    pub show_missing_items: bool,
}

#[derive(Debug, Clone)]
pub struct SyncExternalListOutcome {
    pub list: ExternalListRow,
    pub total_entries: usize,
    pub matched_entries: usize,
    pub synced_collection_items: Option<usize>,
}

pub fn builtin_presets() -> Vec<ExternalListPreset> {
    vec![
        ExternalListPreset {
            id: "imdb_top_250",
            name: "IMDb Top 250",
            description: "IMDb 历史高分电影 Top 250（通过 MDBList 公开 JSON，免 API Key）",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/imdb-top-250/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
        ExternalListPreset {
            id: "mcu_movies",
            name: "漫威电影宇宙 (MCU)",
            description: "按上映顺序整理的漫威系列电影榜单",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/mcu/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
        ExternalListPreset {
            id: "dc_movies",
            name: "DC 电影宇宙",
            description: "DC 超级英雄系列电影榜单",
            provider: "mdblist",
            source_url: "https://mdblist.com/lists/seannaber/dc/json",
            source_list_id: "",
            collection_type: "movies",
            show_missing_items: true,
        },
    ]
}

fn resolve_max_items(max_items: Option<i32>) -> usize {
    max_items
        .filter(|&n| n > 0)
        .map(|n| (n as usize).min(MAX_EXTERNAL_LIST_ITEMS))
        .unwrap_or(MAX_EXTERNAL_LIST_ITEMS)
}

fn normalize_media_type(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "movie" | "movies" => Some("Movie"),
        "show" | "tv" | "series" | "tvshow" | "tvshows" => Some("Series"),
        _ => None,
    }
}

fn matches_collection_type(media_type: &str, collection_type: &str) -> bool {
    match collection_type.trim().to_ascii_lowercase().as_str() {
        "movies" => media_type == "Movie",
        "tvshows" => media_type == "Series",
        _ => matches!(media_type, "Movie" | "Series"),
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn value_as_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
}

fn parse_positive_numeric_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(n) => n.as_u64().filter(|&id| id > 0).map(|id| id.to_string()),
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                trimmed
                    .parse::<u64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .map(|id| id.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_imdb_id(value: Option<&Value>) -> Option<String> {
    non_empty_str(value).map(|s| s.to_ascii_lowercase())
}

fn parse_year_value(value: Option<&Value>) -> Option<i32> {
    let year = match value? {
        Value::Number(n) => n.as_i64().and_then(|y| i32::try_from(y).ok()),
        Value::String(s) => {
            let trimmed = s.trim();
            let prefix = trimmed.get(..4).unwrap_or(trimmed);
            prefix.parse::<i32>().ok()
        }
        _ => None,
    }?;
    (MIN_VALID_YEAR..=MAX_VALID_YEAR)
        .contains(&year)
        .then_some(year)
}

fn parse_year_from_object(obj: &Map<String, Value>) -> Option<i32> {
    parse_year_value(obj.get("release_year"))
        .or_else(|| parse_year_value(obj.get("year")))
        .or_else(|| parse_year_value(obj.get("release_date")))
        .or_else(|| parse_year_value(obj.get("first_air_date")))
}

fn parse_mdblist_rating(obj: &Map<String, Value>) -> Option<f32> {
    for key in ["score_average", "rating", "vote_average"] {
        if let Some(val) = value_as_f64(obj.get(key))
            && (0.0..=100.0).contains(&val)
        {
            let normalized = if val > 10.0 { val / 10.0 } else { val };
            return Some(normalized as f32);
        }
    }
    if let Some(score) = value_as_f64(obj.get("score"))
        && (0.0..=100.0).contains(&score)
    {
        return Some((score / 10.0) as f32);
    }
    None
}

fn normalize_image_url(value: Option<&Value>, tmdb_base: &str) -> Option<String> {
    let raw = non_empty_str(value)?;
    if raw.starts_with("http://") || raw.starts_with("https://") {
        Some(raw)
    } else if raw.starts_with('/') {
        Some(format!("{tmdb_base}{raw}"))
    } else {
        None
    }
}

fn tmdb_genre_name_zh(id: i64) -> Option<&'static str> {
    match id {
        12 => Some("冒险"),
        14 => Some("奇幻"),
        16 => Some("动画"),
        18 => Some("剧情"),
        27 => Some("恐怖"),
        28 => Some("动作"),
        35 => Some("喜剧"),
        36 => Some("历史"),
        37 => Some("西部"),
        53 => Some("惊悚"),
        80 => Some("犯罪"),
        99 => Some("纪录"),
        878 => Some("科幻"),
        9648 => Some("悬疑"),
        10402 => Some("音乐"),
        10749 => Some("爱情"),
        10751 => Some("家庭"),
        10752 => Some("战争"),
        10759 => Some("动作冒险"),
        10762 => Some("儿童"),
        10763 => Some("新闻"),
        10764 => Some("真人秀"),
        10765 => Some("科幻奇幻"),
        10766 => Some("肥皂剧"),
        10767 => Some("脱口秀"),
        10768 => Some("战争政治"),
        10770 => Some("电视电影"),
        _ => None,
    }
}

fn parse_genres_from_object(obj: &Map<String, Value>) -> Value {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(arr) = obj.get("genres").and_then(Value::as_array) {
        for entry in arr {
            let name = match entry {
                Value::String(s) => Some(s.trim()),
                Value::Object(map) => map.get("name").and_then(Value::as_str).map(str::trim),
                _ => None,
            };
            if let Some(name) = name.filter(|s| !s.is_empty())
                && seen.insert(name.to_lowercase())
            {
                out.push(Value::String(name.to_owned()));
            }
        }
    } else if let Some(arr) = obj.get("genre_ids").and_then(Value::as_array) {
        for entry in arr {
            if let Some(name) = entry.as_i64().and_then(tmdb_genre_name_zh)
                && seen.insert(name.to_lowercase())
            {
                out.push(Value::String(name.to_owned()));
            }
        }
    }
    Value::Array(out)
}

struct DedupItemCollector {
    cap: usize,
    seen_tmdb: HashSet<(String, String)>,
    seen_imdb: HashSet<(String, String)>,
    seen_title: HashSet<(String, String)>,
    items: Vec<UpsertExternalListItem>,
}

impl DedupItemCollector {
    fn new(max_items: Option<i32>) -> Self {
        let cap = resolve_max_items(max_items);
        Self {
            cap,
            seen_tmdb: HashSet::new(),
            seen_imdb: HashSet::new(),
            seen_title: HashSet::new(),
            items: Vec::new(),
        }
    }

    fn is_full(&self) -> bool {
        self.items.len() >= self.cap
    }

    fn push_all(&mut self, incoming: impl IntoIterator<Item = UpsertExternalListItem>) {
        for mut item in incoming {
            if self.is_full() {
                break;
            }
            let is_dup_tmdb = item.tmdb_id.as_deref().is_some_and(|id| {
                self.seen_tmdb
                    .contains(&(item.media_type.clone(), id.to_owned()))
            });
            let is_dup_imdb = item.imdb_id.as_deref().is_some_and(|id| {
                self.seen_imdb
                    .contains(&(item.media_type.clone(), id.to_ascii_lowercase()))
            });
            let is_dup_title = item.tmdb_id.is_none()
                && item.imdb_id.is_none()
                && self
                    .seen_title
                    .contains(&(item.media_type.clone(), item.title.to_lowercase()));
            if is_dup_tmdb || is_dup_imdb || is_dup_title {
                continue;
            }
            if let Some(tmdb) = item.tmdb_id.as_ref() {
                self.seen_tmdb
                    .insert((item.media_type.clone(), tmdb.clone()));
            }
            if let Some(imdb) = item.imdb_id.as_ref() {
                self.seen_imdb
                    .insert((item.media_type.clone(), imdb.to_ascii_lowercase()));
            }
            if item.tmdb_id.is_none() && item.imdb_id.is_none() {
                self.seen_title
                    .insert((item.media_type.clone(), item.title.to_lowercase()));
            }
            item.position = (self.items.len() + 1) as i32;
            self.items.push(item);
        }
    }

    fn finish(self) -> Vec<UpsertExternalListItem> {
        self.items
    }
}

fn deduplicate_and_cap_items(
    items: Vec<UpsertExternalListItem>,
    max_items: Option<i32>,
) -> Vec<UpsertExternalListItem> {
    let mut collector = DedupItemCollector::new(max_items);
    collector.push_all(items);
    collector.finish()
}

#[cfg(test)]
mod tests;
