//! Dynamic virtual smart library configuration, normalization, and built-in templates.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Key stored inside `libraries.options` JSONB that identifies a dynamic virtual
/// smart library and holds its normalized [`VirtualLibraryConfig`].
pub const VIRTUAL_LIBRARY_OPTION_KEY: &str = "LinlangVirtualLibrary";

const MAX_STRING_LIST_LEN: usize = 50;
const MAX_EXTERNAL_IDS_LEN: usize = 250;
const MAX_PINNED_ITEMS: usize = 100;
const MIN_YEAR: i32 = 1870;
const MAX_YEAR: i32 = 2150;
const MIN_RATING: f32 = 0.0;
const MAX_RATING: f32 = 10.0;
const MIN_RUNTIME_MINUTES: i32 = 1;
const MAX_RUNTIME_MINUTES: i32 = 1440;
const MIN_ADDED_WITHIN_DAYS: i32 = 1;
const MAX_ADDED_WITHIN_DAYS: i32 = 3650;
const DEFAULT_TASTE_SEED_DAYS: i32 = 90;
const MIN_TASTE_SEED_DAYS: i32 = 1;
const MAX_TASTE_SEED_DAYS: i32 = 365;
const MIN_MAX_ITEMS: i64 = 1;
const MAX_MAX_ITEMS: i64 = 500;

pub use emby_dto::admin::{
    VirtualHdrFilterDto as VirtualHdrFilter, VirtualLibraryModeDto as VirtualLibraryMode,
    VirtualRandomPickEveryDto as VirtualRandomPickEvery,
    VirtualResolutionFilterDto as VirtualResolutionFilter,
    VirtualWatchedFilterDto as VirtualWatchedFilter,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct VirtualLibraryConfig {
    pub mode: VirtualLibraryMode,
    pub source_library_ids: Vec<i64>,
    pub genres: Vec<String>,
    pub exclude_genres: Vec<String>,
    pub tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    pub min_year: Option<i32>,
    pub max_year: Option<i32>,
    pub min_community_rating: Option<f32>,
    pub max_community_rating: Option<f32>,
    pub min_runtime_minutes: Option<i32>,
    pub max_runtime_minutes: Option<i32>,
    pub production_locations: Vec<String>,
    pub studios: Vec<String>,
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub external_ids: Vec<String>,
    pub resolution: VirtualResolutionFilter,
    pub hdr_mode: VirtualHdrFilter,
    pub added_within_days: Option<i32>,
    pub watched_filter: VirtualWatchedFilter,
    pub taste_seed_days: i32,
    pub default_sort_by: String,
    pub default_sort_order: String,
    pub random_pick_every: VirtualRandomPickEvery,
    pub max_items: Option<i64>,
    pub pinned_item_ids: Vec<i64>,
    pub external_list_id: Option<i64>,
}

impl Default for VirtualLibraryConfig {
    fn default() -> Self {
        Self {
            mode: VirtualLibraryMode::Rules,
            source_library_ids: Vec::new(),
            genres: Vec::new(),
            exclude_genres: Vec::new(),
            tags: Vec::new(),
            exclude_tags: Vec::new(),
            min_year: None,
            max_year: None,
            min_community_rating: None,
            max_community_rating: None,
            min_runtime_minutes: None,
            max_runtime_minutes: None,
            production_locations: Vec::new(),
            studios: Vec::new(),
            people: Vec::new(),
            external_ids: Vec::new(),
            resolution: VirtualResolutionFilter::Any,
            hdr_mode: VirtualHdrFilter::Any,
            added_within_days: None,
            watched_filter: VirtualWatchedFilter::Any,
            taste_seed_days: DEFAULT_TASTE_SEED_DAYS,
            default_sort_by: "CommunityRating".into(),
            default_sort_order: "Descending".into(),
            random_pick_every: VirtualRandomPickEvery::None,
            max_items: None,
            pinned_item_ids: Vec::new(),
            external_list_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualLibraryTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub collection_type: String,
    pub config: VirtualLibraryConfig,
}

fn normalize_string_list(values: Vec<String>, max_len: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_owned());
            if out.len() >= max_len {
                break;
            }
        }
    }
    out
}

fn normalize_positive_ids(values: Vec<i64>, max_len: Option<usize>) -> Vec<i64> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in values {
        if id <= 0 || !seen.insert(id) {
            continue;
        }
        out.push(id);
        if max_len.is_some_and(|cap| out.len() >= cap) {
            break;
        }
    }
    out
}

/// Normalizes an external provider ID token into canonical `<provider>:<id>` form:
/// - `"tt0029583"` / `"imdb:tt0029583"` / `"imdb:0029583"` -> `"imdb:tt0029583"`
/// - `"441705"` / `"tmdb:441705"` -> `"tmdb:441705"`
/// - `"tvdb:199360"` -> `"tvdb:199360"`
pub fn normalize_external_id_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let provider = prefix.trim().to_ascii_lowercase();
        let val = rest.trim();
        if val.is_empty() {
            return None;
        }
        match provider.as_str() {
            "imdb" => {
                let lower = val.to_ascii_lowercase();
                let digits = lower.strip_prefix("tt").unwrap_or(&lower);
                if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                    return Some(format!("imdb:tt{digits}"));
                }
                None
            }
            "tmdb" => {
                if val.chars().all(|c| c.is_ascii_digit()) && val != "0" {
                    return Some(format!("tmdb:{val}"));
                }
                None
            }
            "tvdb" => {
                if val.chars().all(|c| c.is_ascii_digit()) && val != "0" {
                    return Some(format!("tvdb:{val}"));
                }
                None
            }
            _ => None,
        }
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(digits) = lower.strip_prefix("tt")
            && !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
        {
            return Some(format!("imdb:tt{digits}"));
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) && trimmed != "0" {
            return Some(format!("tmdb:{trimmed}"));
        }
        None
    }
}

fn normalize_external_ids(values: Vec<String>, max_len: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in values {
        for piece in raw.split([',', ';', '\n', '\r', '\t', ' ']) {
            if let Some(canonical) = normalize_external_id_token(piece)
                && seen.insert(canonical.clone())
            {
                out.push(canonical);
                if out.len() >= max_len {
                    return out;
                }
            }
        }
    }
    out
}

fn normalize_i32_range(
    min: Option<i32>,
    max: Option<i32>,
    lower: i32,
    upper: i32,
) -> (Option<i32>, Option<i32>) {
    let mut min = min.map(|v| v.clamp(lower, upper));
    let mut max = max.map(|v| v.clamp(lower, upper));
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        min = Some(hi);
        max = Some(lo);
    }
    (min, max)
}

fn normalize_rating_range(min: Option<f32>, max: Option<f32>) -> (Option<f32>, Option<f32>) {
    let mut min = min
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(MIN_RATING, MAX_RATING));
    let mut max = max
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(MIN_RATING, MAX_RATING));
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        min = Some(hi);
        max = Some(lo);
    }
    (min, max)
}

fn normalize_sort_by(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "communityrating" => "CommunityRating",
        "datecreated" => "DateCreated",
        "premieredate" => "PremiereDate",
        "productionyear" => "ProductionYear",
        "sortname" => "SortName",
        "random" => "Random",
        "datelastcontentadded" => "DateLastContentAdded",
        "runtime" => "Runtime",
        _ => "CommunityRating",
    }
    .into()
}

fn normalize_sort_order(raw: &str) -> String {
    if raw.trim().eq_ignore_ascii_case("ascending") {
        "Ascending".into()
    } else {
        "Descending".into()
    }
}

impl VirtualLibraryConfig {
    pub fn normalized(mut self) -> Self {
        self.genres = normalize_string_list(self.genres, MAX_STRING_LIST_LEN);
        self.exclude_genres = normalize_string_list(self.exclude_genres, MAX_STRING_LIST_LEN);
        self.tags = normalize_string_list(self.tags, MAX_STRING_LIST_LEN);
        self.exclude_tags = normalize_string_list(self.exclude_tags, MAX_STRING_LIST_LEN);
        self.production_locations =
            normalize_string_list(self.production_locations, MAX_STRING_LIST_LEN);
        self.studios = normalize_string_list(self.studios, MAX_STRING_LIST_LEN);
        self.people = normalize_string_list(self.people, MAX_STRING_LIST_LEN);
        self.external_ids = normalize_external_ids(self.external_ids, MAX_EXTERNAL_IDS_LEN);

        self.source_library_ids = normalize_positive_ids(self.source_library_ids, None);
        self.pinned_item_ids = normalize_positive_ids(self.pinned_item_ids, Some(MAX_PINNED_ITEMS));

        (self.min_year, self.max_year) =
            normalize_i32_range(self.min_year, self.max_year, MIN_YEAR, MAX_YEAR);
        (self.min_community_rating, self.max_community_rating) =
            normalize_rating_range(self.min_community_rating, self.max_community_rating);
        (self.min_runtime_minutes, self.max_runtime_minutes) = normalize_i32_range(
            self.min_runtime_minutes,
            self.max_runtime_minutes,
            MIN_RUNTIME_MINUTES,
            MAX_RUNTIME_MINUTES,
        );

        self.added_within_days = self
            .added_within_days
            .filter(|&days| days > 0)
            .map(|days| days.clamp(MIN_ADDED_WITHIN_DAYS, MAX_ADDED_WITHIN_DAYS));
        self.taste_seed_days = if self.taste_seed_days <= 0 {
            DEFAULT_TASTE_SEED_DAYS
        } else {
            self.taste_seed_days
                .clamp(MIN_TASTE_SEED_DAYS, MAX_TASTE_SEED_DAYS)
        };
        self.max_items = self
            .max_items
            .filter(|&count| count > 0)
            .map(|count| count.clamp(MIN_MAX_ITEMS, MAX_MAX_ITEMS));
        self.external_list_id = self.external_list_id.filter(|&id| id > 0);

        self.default_sort_by = normalize_sort_by(&self.default_sort_by);
        self.default_sort_order = normalize_sort_order(&self.default_sort_order);
        self
    }

    pub fn is_valid_collection_type(collection_type: &str) -> bool {
        matches!(collection_type, "movies" | "tvshows" | "mixed")
    }

    pub fn random_seed_bucket(&self, library_id: i64, now: DateTime<Utc>) -> Option<String> {
        match self.random_pick_every {
            VirtualRandomPickEvery::None => None,
            VirtualRandomPickEvery::Day => {
                Some(format!("vl:{library_id}:day:{}", now.format("%Y-%m-%d")))
            }
            VirtualRandomPickEvery::Week => {
                Some(format!("vl:{library_id}:week:{}", now.format("%G-W%V")))
            }
        }
    }

    pub fn is_dynamic_per_user_or_time(&self) -> bool {
        matches!(
            self.mode,
            VirtualLibraryMode::TasteRecommend | VirtualLibraryMode::ExternalList
        ) || self.watched_filter != VirtualWatchedFilter::Any
            || self.random_pick_every != VirtualRandomPickEvery::None
            || self.added_within_days.is_some()
    }

    pub fn parse_from_library_options(options: &Value) -> Option<Self> {
        let value = options.get(VIRTUAL_LIBRARY_OPTION_KEY)?;
        if !value.is_object() {
            return None;
        }
        serde_json::from_value::<Self>(value.clone())
            .ok()
            .map(Self::normalized)
    }

    pub fn write_into_library_options(options: &mut Value, config: &Self) {
        if !options.is_object() {
            *options = Value::Object(Map::new());
        }
        if let Some(object) = options.as_object_mut()
            && let Ok(serialized) = serde_json::to_value(config.clone().normalized())
        {
            object.insert(VIRTUAL_LIBRARY_OPTION_KEY.into(), serialized);
        }
    }
}

pub fn builtin_templates() -> Vec<VirtualLibraryTemplate> {
    vec![
        VirtualLibraryTemplate {
            id: "taste_recommend".into(),
            name: "猜你喜欢".into(),
            description: "根据你近 90 天的观看与收藏偏好动态推荐未看影片与剧集".into(),
            collection_type: "mixed".into(),
            config: VirtualLibraryConfig {
                mode: VirtualLibraryMode::TasteRecommend,
                watched_filter: VirtualWatchedFilter::Unplayed,
                taste_seed_days: 90,
                random_pick_every: VirtualRandomPickEvery::Day,
                max_items: Some(20),
                default_sort_by: "CommunityRating".into(),
                default_sort_order: "Descending".into(),
                ..VirtualLibraryConfig::default()
            },
        },
        VirtualLibraryTemplate {
            id: "short_high_rated_movies".into(),
            name: "两小时内的高分电影".into(),
            description: "75–120 分钟、8.0 分以上的未看精选电影，每日随机推荐 20 部".into(),
            collection_type: "movies".into(),
            config: VirtualLibraryConfig {
                min_community_rating: Some(8.0),
                min_runtime_minutes: Some(75),
                max_runtime_minutes: Some(120),
                watched_filter: VirtualWatchedFilter::Unplayed,
                random_pick_every: VirtualRandomPickEvery::Day,
                max_items: Some(20),
                ..VirtualLibraryConfig::default()
            },
        },
        VirtualLibraryTemplate {
            id: "recent_high_rated_series".into(),
            name: "近年高分剧集".into(),
            description: "2024 年及以后、8.0 分以上的未看高分剧集，每日随机推荐 20 部".into(),
            collection_type: "tvshows".into(),
            config: VirtualLibraryConfig {
                min_year: Some(2024),
                min_community_rating: Some(8.0),
                watched_filter: VirtualWatchedFilter::Unplayed,
                random_pick_every: VirtualRandomPickEvery::Day,
                max_items: Some(20),
                ..VirtualLibraryConfig::default()
            },
        },
        VirtualLibraryTemplate {
            id: "uhd_dolby_vision".into(),
            name: "4K 杜比视界".into(),
            description: "聚合全库 4K 分辨率且带杜比视界视频轨的电影与剧集".into(),
            collection_type: "mixed".into(),
            config: VirtualLibraryConfig {
                resolution: VirtualResolutionFilter::Uhd4k,
                hdr_mode: VirtualHdrFilter::DolbyVision,
                default_sort_by: "DateCreated".into(),
                default_sort_order: "Descending".into(),
                ..VirtualLibraryConfig::default()
            },
        },
        VirtualLibraryTemplate {
            id: "recent_unwatched".into(),
            name: "最近入库未看".into(),
            description: "近 30 天新入库且尚未观看的影片与剧集".into(),
            collection_type: "mixed".into(),
            config: VirtualLibraryConfig {
                added_within_days: Some(30),
                watched_filter: VirtualWatchedFilter::Unplayed,
                default_sort_by: "DateCreated".into(),
                default_sort_order: "Descending".into(),
                max_items: Some(50),
                ..VirtualLibraryConfig::default()
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::json;

    use super::*;

    #[test]
    fn normalizes_lists_ids_ranges_and_sort_defaults() {
        let mut many_genres: Vec<String> = (0..60).map(|i| format!(" Genre-{i} ")).collect();
        many_genres.insert(0, "   ".into());
        many_genres.insert(2, "genre-0".into());

        let mut many_pins: Vec<i64> = (1..=120).collect();
        many_pins.insert(0, 0);
        many_pins.insert(1, -5);
        many_pins.insert(3, 1);

        let cfg = VirtualLibraryConfig {
            source_library_ids: vec![-1, 0, 10, 5, 10],
            genres: many_genres,
            exclude_genres: vec![" Horror ".into(), "horror".into(), "".into()],
            tags: vec!["4K".into(), "4k".into(), "IMAX".into()],
            exclude_tags: vec!["Cam".into(), "CAM".into()],
            production_locations: vec!["Japan".into(), "japan".into()],
            studios: vec!["A24".into(), " a24 ".into(), "Pixar".into()],
            people: vec![
                " Christopher Nolan ".into(),
                "christopher nolan".into(),
                "  ".into(),
                "Denis Villeneuve".into(),
            ],
            min_year: Some(2030),
            max_year: Some(1999),
            min_community_rating: Some(9.5),
            max_community_rating: Some(7.0),
            min_runtime_minutes: Some(200),
            max_runtime_minutes: Some(90),
            added_within_days: Some(5000),
            taste_seed_days: 0,
            default_sort_by: "datelastcontentadded".into(),
            default_sort_order: "ASCENDING".into(),
            max_items: Some(999),
            pinned_item_ids: many_pins,
            ..VirtualLibraryConfig::default()
        }
        .normalized();

        assert_eq!(cfg.source_library_ids, vec![10, 5]);
        assert_eq!(cfg.genres.len(), 50);
        assert_eq!(cfg.genres[0], "Genre-0");
        assert_eq!(cfg.exclude_genres, vec!["Horror"]);
        assert_eq!(cfg.tags, vec!["4K", "IMAX"]);
        assert_eq!(cfg.exclude_tags, vec!["Cam"]);
        assert_eq!(cfg.production_locations, vec!["Japan"]);
        assert_eq!(cfg.studios, vec!["A24", "Pixar"]);
        assert_eq!(cfg.people, vec!["Christopher Nolan", "Denis Villeneuve"]);

        assert_eq!(cfg.min_year, Some(1999));
        assert_eq!(cfg.max_year, Some(2030));
        assert_eq!(cfg.min_community_rating, Some(7.0));
        assert_eq!(cfg.max_community_rating, Some(9.5));
        assert_eq!(cfg.min_runtime_minutes, Some(90));
        assert_eq!(cfg.max_runtime_minutes, Some(200));

        assert_eq!(cfg.added_within_days, Some(3650));
        assert_eq!(cfg.taste_seed_days, 90);
        assert_eq!(cfg.max_items, Some(500));
        assert_eq!(cfg.default_sort_by, "DateLastContentAdded");
        assert_eq!(cfg.default_sort_order, "Ascending");
        assert_eq!(cfg.pinned_item_ids.len(), 100);
        assert_eq!(cfg.pinned_item_ids[0], 1);
        assert_eq!(cfg.pinned_item_ids[99], 100);
    }

    #[test]
    fn normalizes_nan_infinite_non_positive_and_clamps_bounds() {
        let cfg = VirtualLibraryConfig {
            min_year: Some(1500),
            max_year: Some(3000),
            min_community_rating: Some(f32::NAN),
            max_community_rating: Some(f32::INFINITY),
            min_runtime_minutes: Some(0),
            max_runtime_minutes: Some(9999),
            added_within_days: Some(0),
            taste_seed_days: 999,
            max_items: Some(-10),
            default_sort_by: "InvalidKey".into(),
            default_sort_order: "weird".into(),
            ..VirtualLibraryConfig::default()
        }
        .normalized();

        assert_eq!(cfg.min_year, Some(1870));
        assert_eq!(cfg.max_year, Some(2150));
        assert_eq!(cfg.min_community_rating, None);
        assert_eq!(cfg.max_community_rating, None);
        assert_eq!(cfg.min_runtime_minutes, Some(1));
        assert_eq!(cfg.max_runtime_minutes, Some(1440));
        assert_eq!(cfg.added_within_days, None);
        assert_eq!(cfg.taste_seed_days, 365);
        assert_eq!(cfg.max_items, None);
        assert_eq!(cfg.default_sort_by, "CommunityRating");
        assert_eq!(cfg.default_sort_order, "Descending");
    }

    #[test]
    fn computes_random_seed_buckets_for_none_day_and_week() {
        let now = Utc.with_ymd_and_hms(2026, 1, 2, 12, 0, 0).unwrap();

        let mut cfg = VirtualLibraryConfig::default();
        assert_eq!(cfg.random_seed_bucket(42, now), None);

        cfg.random_pick_every = VirtualRandomPickEvery::Day;
        assert_eq!(
            cfg.random_seed_bucket(42, now),
            Some("vl:42:day:2026-01-02".into())
        );

        cfg.random_pick_every = VirtualRandomPickEvery::Week;
        assert_eq!(
            cfg.random_seed_bucket(42, now),
            Some("vl:42:week:2026-W01".into())
        );
    }

    #[test]
    fn round_trips_library_options_and_rejects_non_object_marker() {
        assert_eq!(
            VirtualLibraryConfig::parse_from_library_options(&json!({})),
            None
        );
        assert_eq!(
            VirtualLibraryConfig::parse_from_library_options(&json!({
                VIRTUAL_LIBRARY_OPTION_KEY: true
            })),
            None
        );

        let config = VirtualLibraryConfig {
            mode: VirtualLibraryMode::TasteRecommend,
            resolution: VirtualResolutionFilter::Uhd4k,
            hdr_mode: VirtualHdrFilter::DolbyVision,
            watched_filter: VirtualWatchedFilter::Unplayed,
            random_pick_every: VirtualRandomPickEvery::Week,
            min_year: Some(2025),
            max_year: Some(2020),
            ..VirtualLibraryConfig::default()
        };
        let mut options = json!("not-an-object");
        VirtualLibraryConfig::write_into_library_options(&mut options, &config);
        assert!(options.is_object());
        assert_eq!(options[VIRTUAL_LIBRARY_OPTION_KEY]["Resolution"], "4k");
        assert_eq!(
            options[VIRTUAL_LIBRARY_OPTION_KEY]["HdrMode"],
            "dolby_vision"
        );
        assert_eq!(
            options[VIRTUAL_LIBRARY_OPTION_KEY]["Mode"],
            "taste_recommend"
        );

        let parsed = VirtualLibraryConfig::parse_from_library_options(&options).unwrap();
        assert_eq!(parsed, config.normalized());
        assert_eq!(parsed.min_year, Some(2020));
        assert_eq!(parsed.max_year, Some(2025));
    }

    #[test]
    fn dynamic_flag_and_collection_type_validation_work() {
        assert!(VirtualLibraryConfig::is_valid_collection_type("movies"));
        assert!(VirtualLibraryConfig::is_valid_collection_type("tvshows"));
        assert!(VirtualLibraryConfig::is_valid_collection_type("mixed"));
        assert!(!VirtualLibraryConfig::is_valid_collection_type("music"));
        assert!(!VirtualLibraryConfig::is_valid_collection_type("boxsets"));

        let base = VirtualLibraryConfig::default();
        assert!(!base.is_dynamic_per_user_or_time());

        let taste = VirtualLibraryConfig {
            mode: VirtualLibraryMode::TasteRecommend,
            ..base.clone()
        };
        assert!(taste.is_dynamic_per_user_or_time());

        let watched = VirtualLibraryConfig {
            watched_filter: VirtualWatchedFilter::Favorite,
            ..base.clone()
        };
        assert!(watched.is_dynamic_per_user_or_time());

        let random = VirtualLibraryConfig {
            random_pick_every: VirtualRandomPickEvery::Day,
            ..base.clone()
        };
        assert!(random.is_dynamic_per_user_or_time());

        let recent = VirtualLibraryConfig {
            added_within_days: Some(7),
            ..base.clone()
        };
        assert!(recent.is_dynamic_per_user_or_time());

        let external = VirtualLibraryConfig {
            mode: VirtualLibraryMode::ExternalList,
            external_list_id: Some(99),
            ..base
        };
        assert!(external.is_dynamic_per_user_or_time());
    }

    #[test]
    fn external_list_mode_round_trips_and_normalizes_id() {
        let mut options = json!({});
        let cfg = VirtualLibraryConfig {
            mode: VirtualLibraryMode::ExternalList,
            external_list_id: Some(42),
            ..VirtualLibraryConfig::default()
        };
        VirtualLibraryConfig::write_into_library_options(&mut options, &cfg);
        assert_eq!(options[VIRTUAL_LIBRARY_OPTION_KEY]["Mode"], "external_list");
        assert_eq!(options[VIRTUAL_LIBRARY_OPTION_KEY]["ExternalListId"], 42);

        let parsed = VirtualLibraryConfig::parse_from_library_options(&options).unwrap();
        assert_eq!(parsed.mode, VirtualLibraryMode::ExternalList);
        assert_eq!(parsed.external_list_id, Some(42));

        let non_positive = VirtualLibraryConfig {
            mode: VirtualLibraryMode::ExternalList,
            external_list_id: Some(0),
            ..VirtualLibraryConfig::default()
        }
        .normalized();
        assert_eq!(non_positive.external_list_id, None);

        let legacy_json = json!({
            VIRTUAL_LIBRARY_OPTION_KEY: {
                "Mode": "rules",
                "Genres": ["Sci-Fi"]
            }
        });
        let legacy_parsed = VirtualLibraryConfig::parse_from_library_options(&legacy_json).unwrap();
        assert_eq!(legacy_parsed.mode, VirtualLibraryMode::Rules);
        assert_eq!(legacy_parsed.external_list_id, None);
    }

    #[test]
    fn builtin_templates_are_valid_and_normalized() {
        let templates = builtin_templates();
        assert_eq!(templates.len(), 5);
        let ids: Vec<&str> = templates.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "taste_recommend",
                "short_high_rated_movies",
                "recent_high_rated_series",
                "uhd_dolby_vision",
                "recent_unwatched",
            ]
        );
        for template in templates {
            assert!(VirtualLibraryConfig::is_valid_collection_type(
                &template.collection_type
            ));
            assert!(!template.name.is_empty());
            assert!(!template.description.is_empty());
            assert_eq!(template.config, template.config.clone().normalized());
        }
    }
}
