//! Provider definitions (Trakt & DuckLog) and cross-provider external ID matching.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;

/// Compile-time OAuth client IDs injected via CI secrets
/// (`LINLANG_TRAKT_CLIENT_ID`, `LINLANG_DUCKLOG_CLIENT_ID`).
/// Neither Trakt PKCE/Public apps nor DuckLog public clients require a
/// `client_secret`; source builds without these env vars leave the
/// corresponding provider unconfigured.
pub const TRAKT_BUILTIN_CLIENT_ID: Option<&str> = option_env!("LINLANG_TRAKT_CLIENT_ID");
pub const DUCKLOG_BUILTIN_CLIENT_ID: Option<&str> = option_env!("LINLANG_DUCKLOG_CLIENT_ID");

fn non_empty_trimmed(raw: Option<&'static str>) -> Option<&'static str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

pub const TRAKT_API_BASE_URL: &str = "https://api.trakt.tv";
pub const TRAKT_AUTH_BASE_URL: &str = "https://auth.trakt.tv";
pub const DUCKLOG_API_BASE_URL: &str = "https://ducklog-api.feifeiduck.cn";
pub const DUCKLOG_AUTH_BASE_URL: &str = "https://ducklog.feifeiduck.cn";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrobbleProvider {
    Trakt,
    DuckLog,
}

impl ScrobbleProvider {
    pub const ALL: [ScrobbleProvider; 2] = [ScrobbleProvider::Trakt, ScrobbleProvider::DuckLog];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trakt => "trakt",
            Self::DuckLog => "ducklog",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trakt" => Some(Self::Trakt),
            "ducklog" => Some(Self::DuckLog),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Trakt => "Trakt",
            Self::DuckLog => "DuckLog",
        }
    }

    pub fn default_api_base_url(self) -> &'static str {
        match self {
            Self::Trakt => TRAKT_API_BASE_URL,
            Self::DuckLog => DUCKLOG_API_BASE_URL,
        }
    }

    pub fn default_auth_base_url(self) -> &'static str {
        match self {
            Self::Trakt => TRAKT_AUTH_BASE_URL,
            Self::DuckLog => DUCKLOG_AUTH_BASE_URL,
        }
    }

    pub fn builtin_client_id(self) -> Option<&'static str> {
        match self {
            Self::Trakt => non_empty_trimmed(TRAKT_BUILTIN_CLIENT_ID),
            Self::DuckLog => non_empty_trimmed(DUCKLOG_BUILTIN_CLIENT_ID),
        }
    }

    /// Builds the browser URL shown to the user for Device Code authorization.
    /// DuckLog's `/activate` page reads `?code=` and pre-fills the 8-char code.
    pub fn activate_url(self, verification_url: &str, user_code: &str) -> String {
        let base = verification_url.trim();
        match self {
            Self::DuckLog => {
                let sep = if base.contains('?') { '&' } else { '?' };
                format!("{base}{sep}code={}", urlencoding::encode(user_code.trim()))
            }
            Self::Trakt => base.to_string(),
        }
    }

    /// DuckLog does not implement `/sync/collection*` (returns 404).
    pub fn supports_collection(self) -> bool {
        matches!(self, Self::Trakt)
    }

    /// Per Trakt's July 2026 pagination/API update, `/sync/watched/shows` omits
    /// season/episode detail unless `extended=progress` is explicitly requested.
    pub fn watched_shows_requires_progress_extended(self) -> bool {
        matches!(self, Self::Trakt)
    }

    /// DuckLog supports a 60-second replay window for the previous `refresh_token`
    /// after an ambiguous network timeout. Trakt refresh tokens are single-use.
    pub fn supports_refresh_token_replay(self) -> bool {
        matches!(self, Self::DuckLog)
    }
}

impl std::fmt::Display for ScrobbleProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional endpoint/pacing overrides used strictly by integration tests to
/// point Trakt / DuckLog requests at a local mock HTTP server. Never exposed
/// via HTTP routes or runtime user configuration.
#[derive(Debug, Clone, Default)]
pub struct ScrobbleEndpointOverride {
    pub api_base_url: String,
    pub auth_base_url: String,
    pub client_id: Option<String>,
}

pub const DEFAULT_LIBRARY_SYNC_DEBOUNCE: Duration = Duration::from_secs(15);
pub const MAX_EPISODE_RANGE_SPAN: i32 = 16;

#[derive(Debug, Clone, Default)]
pub struct ScrobbleRuntimeOverrides {
    pub endpoints: HashMap<ScrobbleProvider, ScrobbleEndpointOverride>,
    pub write_spacing: Option<Duration>,
    pub device_code_spacing: Option<Duration>,
    pub library_sync_debounce: Option<Duration>,
}

impl ScrobbleRuntimeOverrides {
    pub fn library_sync_debounce(&self) -> Duration {
        self.library_sync_debounce
            .unwrap_or(DEFAULT_LIBRARY_SYNC_DEBOUNCE)
    }

    pub fn api_base_url(&self, provider: ScrobbleProvider) -> &str {
        self.endpoints
            .get(&provider)
            .map(|entry| entry.api_base_url.trim_end_matches('/'))
            .unwrap_or_else(|| provider.default_api_base_url())
    }

    pub fn auth_base_url(&self, provider: ScrobbleProvider) -> &str {
        self.endpoints
            .get(&provider)
            .map(|entry| entry.auth_base_url.trim_end_matches('/'))
            .unwrap_or_else(|| provider.default_auth_base_url())
    }

    pub fn client_id(&self, provider: ScrobbleProvider) -> Option<&str> {
        self.endpoints
            .get(&provider)
            .and_then(|entry| entry.client_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| provider.builtin_client_id())
    }
}

/// Provider-agnostic media external identifiers.
///
/// We intentionally exclude `ids.trakt` because DuckLog sets `ids.trakt == tmdb`
/// while Trakt uses its own ID space; matching strictly on `tmdb`, `imdb`, and
/// `tvdb` keeps multi-provider bindings completely isolated and unambiguous.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalMediaIds {
    pub tmdb: Option<u64>,
    pub imdb: Option<String>,
    pub tvdb: Option<u64>,
}

impl ExternalMediaIds {
    /// Extracts `tmdb`, `imdb`, and `tvdb` from Linlang's `provider_ids` JSON
    /// object (case-insensitive keys, accepts both string and integer values,
    /// discards zero/negative/empty values).
    pub fn from_provider_ids_json(value: &Value) -> Self {
        Self::from_provider_keys(value, "tmdb", "tvdb", "imdb")
    }

    fn from_provider_keys(value: &Value, tmdb: &str, tvdb: &str, imdb: &str) -> Self {
        let Some(map) = value.as_object() else {
            return Self::default();
        };
        let mut out = Self::default();
        for (key, val) in map {
            let key = key.trim();
            if key.eq_ignore_ascii_case(tmdb) && out.tmdb.is_none() {
                out.tmdb = parse_positive_u64(val);
            } else if key.eq_ignore_ascii_case(tvdb) && out.tvdb.is_none() {
                out.tvdb = parse_positive_u64(val);
            } else if key.eq_ignore_ascii_case(imdb) && out.imdb.is_none() {
                out.imdb = parse_non_empty_string(val);
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.tmdb.is_none() && self.imdb.is_none() && self.tvdb.is_none()
    }

    /// Serializes into a Trakt API v2 `ids` object. Returns `None` if no valid
    /// external identifier is present.
    pub fn to_trakt_ids_json(&self) -> Option<Value> {
        if self.is_empty() {
            return None;
        }
        let mut obj = serde_json::Map::new();
        if let Some(tmdb) = self.tmdb {
            obj.insert("tmdb".into(), json!(tmdb));
        }
        if let Some(imdb) = self.imdb.as_deref() {
            obj.insert("imdb".into(), json!(imdb));
        }
        if let Some(tvdb) = self.tvdb {
            obj.insert("tvdb".into(), json!(tvdb));
        }
        Some(Value::Object(obj))
    }

    /// Matches two external-ID sets by the highest-priority identifier present
    /// on BOTH sides (`tmdb` → `imdb` → `tvdb`). An explicit mismatch on a
    /// higher-priority ID (e.g. different TMDB IDs) immediately returns `false`
    /// instead of falling through to a secondary ID.
    pub fn matches(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.tmdb, other.tmdb) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (self.imdb.as_deref(), other.imdb.as_deref()) {
            return a.eq_ignore_ascii_case(b);
        }
        if let (Some(a), Some(b)) = (self.tvdb, other.tvdb) {
            return a == b;
        }
        false
    }
}

/// Extracts `tmdb`, `imdb`, and `tvdb` from a Trakt/DuckLog response `ids` object.
pub fn parse_remote_ids(value: Option<&Value>) -> ExternalMediaIds {
    let Some(value) = value else {
        return ExternalMediaIds::default();
    };
    ExternalMediaIds::from_provider_ids_json(value)
}

/// Resolves the Series external IDs for an Episode, preferring the parent
/// Series entity's `provider_ids` when available and falling back to an
/// episode's own `TmdbSeries` / `TvdbSeries` / `ImdbSeries` only when the
/// parent Series has no trusted external IDs (aligned with `user_data_key.rs`).
pub fn resolve_episode_series_ids(
    series_provider_ids: Option<&Value>,
    episode_provider_ids: &Value,
) -> ExternalMediaIds {
    if let Some(series_json) = series_provider_ids {
        let ids = ExternalMediaIds::from_provider_ids_json(series_json);
        if !ids.is_empty() {
            return ids;
        }
    }
    ExternalMediaIds::from_provider_keys(
        episode_provider_ids,
        "tmdbseries",
        "tvdbseries",
        "imdbseries",
    )
}

/// Extracts an Episode's own external IDs (`tmdb`, `imdb`, `tvdb`), guarding
/// against mis-scraped NFOs that copied the parent Series's IDs onto the episode.
pub fn extract_episode_own_ids(
    episode_provider_ids: &Value,
    show_ids: &ExternalMediaIds,
) -> ExternalMediaIds {
    let mut own_ids = ExternalMediaIds::from_provider_ids_json(episode_provider_ids);
    if own_ids == *show_ids {
        return ExternalMediaIds::default();
    }
    if let (Some(ep_imdb), Some(show_imdb)) = (own_ids.imdb.as_deref(), show_ids.imdb.as_deref())
        && ep_imdb.eq_ignore_ascii_case(show_imdb)
    {
        own_ids.imdb = None;
    }
    own_ids
}

/// Resolves the inclusive ending episode number for a multi-episode file
/// (`start_episode..=end`), checking `IndexNumberEnd` first and falling back
/// to explicit multi-episode filename patterns (`S01E01-E02`, `S01E01E02`,
/// `1x01-02`, `E01-E02`, `第01-02集`) bounded by [`MAX_EPISODE_RANGE_SPAN`].
pub fn resolve_episode_range_end(
    season: i32,
    start_episode: i32,
    explicit_end: Option<i32>,
    media_path: Option<&str>,
) -> i32 {
    if start_episode < 0 || season < 0 {
        return start_episode;
    }
    if let Some(end) = explicit_end {
        return if is_valid_episode_span(start_episode, end) {
            end
        } else {
            start_episode
        };
    }
    let Some(path) = media_path else {
        return start_episode;
    };
    let stem = extract_media_filename_stem(path);
    if stem.is_empty() {
        return start_episode;
    }
    parse_episode_range_from_stem(stem, season, start_episode).unwrap_or(start_episode)
}

fn is_valid_episode_span(start: i32, end: i32) -> bool {
    start >= 0 && end > start && (end - start) <= MAX_EPISODE_RANGE_SPAN
}

fn extract_media_filename_stem(path: &str) -> &str {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let file_name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return file_name;
    };
    if !stem.is_empty() && is_known_media_extension(ext) {
        stem
    } else {
        file_name
    }
}

fn is_known_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv"
            | "mp4"
            | "avi"
            | "strm"
            | "ts"
            | "m2ts"
            | "mov"
            | "wmv"
            | "flv"
            | "webm"
            | "iso"
            | "rmvb"
            | "mpg"
            | "mpeg"
            | "m4v"
            | "ogm"
            | "vob"
            | "3gp"
    )
}

fn parse_episode_range_from_stem(stem: &str, season: i32, start: i32) -> Option<i32> {
    let mut prev_ch: Option<char> = None;
    let mut saw_explicit_s_e_tag = false;
    for (idx, ch) in stem.char_indices() {
        let rest = &stem[idx..];
        let at_word_start = prev_ch.is_none_or(|p| !p.is_ascii_alphanumeric());
        if ch == '第'
            && let Some(end) = try_match_cjk_range_at(rest, start)
        {
            return Some(end);
        }
        if at_word_start {
            if matches!(ch, 's' | 'S') {
                if starts_with_season_ep_prefix(rest).is_some() {
                    saw_explicit_s_e_tag = true;
                }
                if let Some(end) = try_match_s_e_range_at(rest, season, start) {
                    return Some(end);
                }
            } else if ch.is_ascii_digit()
                && let Some(end) = try_match_x_range_at(rest, season, start)
            {
                return Some(end);
            }
        }
        prev_ch = Some(ch);
    }

    if saw_explicit_s_e_tag {
        return None;
    }

    prev_ch = None;
    for (idx, ch) in stem.char_indices() {
        let at_word_start = prev_ch.is_none_or(|p| !p.is_ascii_alphanumeric());
        if at_word_start
            && matches!(ch, 'e' | 'E')
            && let Some(end) = try_match_ep_only_range_at(&stem[idx..], start)
        {
            return Some(end);
        }
        prev_ch = Some(ch);
    }
    None
}

fn starts_with_season_ep_prefix(s: &str) -> Option<(i32, &str)> {
    let after_s = strip_ascii_ci_char(s, 's')?;
    let (s_num, after_s_digits) = parse_leading_episode_int(after_s, 4)?;
    let after_sep = trim_episode_seps(after_s_digits);
    let after_e = strip_ep_prefix(after_sep)?;
    Some((s_num, after_e))
}

fn try_match_s_e_range_at(s: &str, season: i32, start: i32) -> Option<i32> {
    let (s_num, after_e) = starts_with_season_ep_prefix(s)?;
    if s_num != season {
        return None;
    }
    let (e_start, rest) = parse_leading_episode_int(after_e, 4)?;
    if e_start != start {
        return None;
    }
    parse_ep_range_continuation(start, rest)
}

fn try_match_x_range_at(s: &str, season: i32, start: i32) -> Option<i32> {
    let (s_num, after_s) = parse_leading_episode_int(s, 4)?;
    if s_num != season {
        return None;
    }
    let after_x = strip_ascii_ci_char(after_s, 'x')?;
    let (e_start, after_start) = parse_leading_episode_int(after_x, 4)?;
    if e_start != start {
        return None;
    }
    let after_dash = after_start.strip_prefix(['-', '~'])?;
    let candidate = if let Some((s2, after_s2)) = parse_leading_episode_int(after_dash, 4)
        && s2 == season
        && let Some(after_x2) = strip_ascii_ci_char(after_s2, 'x')
    {
        after_x2
    } else {
        after_dash
    };
    let (end_num, tail) = parse_leading_episode_int(candidate, 4)?;
    (is_valid_episode_span(start, end_num) && has_valid_range_tail(tail)).then_some(end_num)
}

fn try_match_ep_only_range_at(s: &str, start: i32) -> Option<i32> {
    let after_ep = strip_ep_prefix(s)?;
    let (e_start, rest) = parse_leading_episode_int(after_ep, 4)?;
    if e_start != start {
        return None;
    }
    parse_ep_range_continuation(start, rest)
}

fn try_match_cjk_range_at(s: &str, start: i32) -> Option<i32> {
    let after_di = s.strip_prefix('第')?;
    let (e_start, after_start) = parse_leading_episode_int(trim_episode_seps(after_di), 4)?;
    if e_start != start {
        return None;
    }
    let after_sep = after_start
        .trim_start_matches([' ', '.', '_'])
        .strip_prefix(['-', '~', '至', '到'])?;
    let (end_num, after_end) = parse_leading_episode_int(trim_episode_seps(after_sep), 4)?;
    let tail = trim_episode_seps(after_end);
    let has_unit = tail.starts_with(['集', '话', '話', '期']);
    (has_unit && is_valid_episode_span(start, end_num)).then_some(end_num)
}

fn parse_ep_range_continuation(start: i32, rest: &str) -> Option<i32> {
    let (first_end, mut tail) = if let Some(after_dash) = rest.strip_prefix(['-', '~']) {
        let after_opt_ep = strip_ep_prefix(after_dash).unwrap_or(after_dash);
        parse_leading_episode_int(after_opt_ep, 4)?
    } else {
        let after_sep = trim_episode_seps(rest);
        let after_req_ep = strip_ep_prefix(after_sep)?;
        parse_leading_episode_int(after_req_ep, 4)?
    };
    if !is_valid_episode_span(start, first_end) || !has_valid_range_tail(tail) {
        return None;
    }
    let mut current_end = first_end;
    while let Some((next_end, next_tail)) = parse_chained_explicit_ep(tail) {
        if next_end <= current_end
            || !is_valid_episode_span(start, next_end)
            || !has_valid_range_tail(next_tail)
        {
            break;
        }
        current_end = next_end;
        tail = next_tail;
    }
    Some(current_end)
}

fn parse_chained_explicit_ep(s: &str) -> Option<(i32, &str)> {
    let after_sep = s
        .strip_prefix(['-', '~'])
        .unwrap_or_else(|| trim_episode_seps(s));
    let after_ep = strip_ep_prefix(after_sep)?;
    parse_leading_episode_int(after_ep, 4)
}

fn strip_ep_prefix(s: &str) -> Option<&str> {
    let after_e = strip_ascii_ci_char(s, 'e')?;
    Some(strip_ascii_ci_char(after_e, 'p').unwrap_or(after_e))
}

fn strip_ascii_ci_char(s: &str, expected_lower: char) -> Option<&str> {
    let mut chars = s.chars();
    let first = chars.next()?;
    (first.to_ascii_lowercase() == expected_lower).then_some(chars.as_str())
}

fn trim_episode_seps(s: &str) -> &str {
    s.trim_start_matches([' ', '.', '_', '-'])
}

fn parse_leading_episode_int(s: &str, max_digits: usize) -> Option<(i32, &str)> {
    let digit_len = s.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 || digit_len > max_digits {
        return None;
    }
    let val = s[..digit_len].parse::<i32>().ok()?;
    Some((val, &s[digit_len..]))
}

fn has_valid_range_tail(tail: &str) -> bool {
    let Some(first) = tail.chars().next() else {
        return true;
    };
    if !first.is_ascii_alphanumeric() {
        return true;
    }
    if matches!(first, 'v' | 'V') {
        let rest = &tail[first.len_utf8()..];
        if let Some((_, after_ver)) = parse_leading_episode_int(rest, 2) {
            return after_ver
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric());
        }
        return false;
    }
    if matches!(first, 'e' | 'E')
        && let Some(after_ep) = strip_ep_prefix(tail)
    {
        return parse_leading_episode_int(after_ep, 4).is_some();
    }
    false
}

fn parse_positive_u64(val: &Value) -> Option<u64> {
    match val {
        Value::Number(num) => num.as_u64().filter(|&n| n > 0),
        Value::String(s) => s.trim().parse::<u64>().ok().filter(|&n| n > 0),
        _ => None,
    }
}

fn parse_non_empty_string(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_endpoints_and_capabilities_match_specs() {
        assert_eq!(
            ScrobbleProvider::Trakt.default_api_base_url(),
            "https://api.trakt.tv"
        );
        assert_eq!(
            ScrobbleProvider::Trakt.default_auth_base_url(),
            "https://auth.trakt.tv"
        );
        assert_eq!(
            ScrobbleProvider::Trakt.builtin_client_id(),
            non_empty_trimmed(TRAKT_BUILTIN_CLIENT_ID)
        );
        assert!(ScrobbleProvider::Trakt.supports_collection());
        assert!(ScrobbleProvider::Trakt.watched_shows_requires_progress_extended());
        assert!(!ScrobbleProvider::Trakt.supports_refresh_token_replay());

        assert_eq!(
            ScrobbleProvider::DuckLog.default_api_base_url(),
            "https://ducklog-api.feifeiduck.cn"
        );
        assert_eq!(
            ScrobbleProvider::DuckLog.default_auth_base_url(),
            "https://ducklog.feifeiduck.cn"
        );
        assert_eq!(
            ScrobbleProvider::DuckLog.builtin_client_id(),
            non_empty_trimmed(DUCKLOG_BUILTIN_CLIENT_ID)
        );
        assert!(!ScrobbleProvider::DuckLog.supports_collection());
        assert!(!ScrobbleProvider::DuckLog.watched_shows_requires_progress_extended());
        assert!(ScrobbleProvider::DuckLog.supports_refresh_token_replay());

        let mut overrides = ScrobbleRuntimeOverrides::default();
        overrides.endpoints.insert(
            ScrobbleProvider::DuckLog,
            ScrobbleEndpointOverride {
                api_base_url: "http://127.0.0.1:9999".into(),
                auth_base_url: "http://127.0.0.1:9999".into(),
                client_id: Some("  custom-test-id  ".into()),
            },
        );
        assert_eq!(
            overrides.client_id(ScrobbleProvider::DuckLog),
            Some("custom-test-id")
        );
    }

    #[test]
    fn ducklog_activate_url_prefills_code() {
        assert_eq!(
            ScrobbleProvider::DuckLog
                .activate_url("https://ducklog.feifeiduck.cn/activate", "ABCD2345"),
            "https://ducklog.feifeiduck.cn/activate?code=ABCD2345"
        );
        assert_eq!(
            ScrobbleProvider::Trakt.activate_url("https://auth.trakt.tv/activate", "ABCD2345"),
            "https://auth.trakt.tv/activate"
        );
    }

    #[test]
    fn external_ids_parse_case_insensitively_and_ignore_trakt_and_zero() {
        let local = ExternalMediaIds::from_provider_ids_json(&json!({
            "Tmdb": "1396",
            "Imdb": " tt0903747 ",
            "Tvdb": 0,
            "Trakt": 999999
        }));
        assert_eq!(local.tmdb, Some(1396));
        assert_eq!(local.imdb.as_deref(), Some("tt0903747"));
        assert_eq!(local.tvdb, None);

        let serialized = local.to_trakt_ids_json().expect("non-empty ids");
        assert_eq!(serialized.get("tmdb"), Some(&json!(1396)));
        assert_eq!(serialized.get("imdb"), Some(&json!("tt0903747")));
        assert!(serialized.get("trakt").is_none());
        assert!(serialized.get("tvdb").is_none());
    }

    #[test]
    fn resolve_episode_series_ids_prefers_series_over_stale_episode_tag() {
        let series = json!({"Tmdb": "1396"});
        let ep = json!({
            "TmdbSeries": "9999",
            " tvDBSeries ": 12,
            "IMDBSERIES": " tt42 ",
            "Tmdb": "62086",
            "Tvdb": 99,
            "Imdb": "tt100"
        });
        let resolved = resolve_episode_series_ids(Some(&series), &ep);
        assert_eq!(resolved.tmdb, Some(1396));
        assert_eq!(resolved.tvdb, None);
        assert_eq!(resolved.imdb, None);

        let fallback = resolve_episode_series_ids(Some(&json!({})), &ep);
        assert_eq!(fallback.tmdb, Some(9999));
        assert_eq!(fallback.tvdb, Some(12));
        assert_eq!(fallback.imdb.as_deref(), Some("tt42"));
    }

    #[test]
    fn external_ids_do_not_false_match_when_higher_priority_id_conflicts() {
        let a = ExternalMediaIds {
            tmdb: Some(100),
            imdb: Some("tt0000001".into()),
            tvdb: None,
        };
        let b = ExternalMediaIds {
            tmdb: Some(200),
            imdb: Some("tt0000001".into()),
            tvdb: None,
        };
        assert!(
            !a.matches(&b),
            "conflicting TMDB IDs must not match via IMDb"
        );

        let c = ExternalMediaIds {
            tmdb: None,
            imdb: Some("TT0000001".into()),
            tvdb: None,
        };
        assert!(a.matches(&c), "missing TMDB on one side falls back to IMDb");
    }

    #[test]
    fn resolve_episode_range_end_handles_multi_episode_patterns_and_rejects_false_positives() {
        // Explicit IndexNumberEnd takes precedence when plausible and rejects bad spans.
        assert_eq!(resolve_episode_range_end(1, 1, Some(3), None), 3);
        assert_eq!(
            resolve_episode_range_end(1, 1, Some(25), Some("/tv/S01E01-E02.mkv")),
            1,
            "implausible explicit IndexNumberEnd (> 16 span) must not fall through"
        );
        assert_eq!(resolve_episode_range_end(1, 5, Some(5), None), 5);

        // Standard SxxExx multi-episode filenames.
        for (path, season, start, expected_end) in [
            (
                "/media/Show/Season 1/Show.S01E01-E02.1080p.WEB-DL.mkv",
                1,
                1,
                2,
            ),
            ("/media/Show/Show s01e01-02.mp4", 1, 1, 2),
            ("/media/Show/Show.S01E01E02.mkv", 1, 1, 2),
            ("/media/Show/Show.S01E01E02E03.mkv", 1, 1, 3),
            ("/media/Show/Show.S01E01~E03v2.mkv", 1, 1, 3),
            ("/media/Show/Show.S01E01-EP02.strm", 1, 1, 2),
            ("/media/Show/Show.1x01-02.avi", 1, 1, 2),
            ("/media/Show/Show.1x01-1x03.mkv", 1, 1, 3),
            ("/media/Anime/[Sub] Frieren - E01-E02 [1080p].mkv", 1, 1, 2),
            ("/media/Anime/EP05-06.mkv", 1, 5, 6),
            ("/media/Anime/葬送的芙莉莲第01-02集.mkv", 1, 1, 2),
            ("/media/Anime/番剧 第 03 至 04 话 1080P.mp4", 1, 3, 4),
        ] {
            assert_eq!(
                resolve_episode_range_end(season, start, None, Some(path)),
                expected_end,
                "failed for {path}"
            );
        }

        // False positives and span > 16 must return start_episode unchanged.
        for (path, season, start) in [
            ("/media/Show/Show.S01E01-1080p.mkv", 1, 1),
            ("/media/Show/Show.S01E01-720p.mkv", 1, 1),
            ("/media/Show/Show.S01E01-265.mkv", 1, 1),
            ("/media/Anime/LongAnime.S01E260-265p.mkv", 1, 260),
            ("/media/Show/Show.S01E01-E20.mkv", 1, 1),
            ("/media/Show/Show.S02E01-E02.mkv", 1, 1),
            ("/media/Show/Show.S01.E02-E03.mkv", 1, 1),
            ("/media/Show/Show.S01E01.2024.mkv", 1, 1),
        ] {
            assert_eq!(
                resolve_episode_range_end(season, start, None, Some(path)),
                start,
                "must reject false positive for {path}"
            );
        }
    }

    #[test]
    fn extract_episode_own_ids_guards_against_copied_parent_show_ids() {
        let show_ids = ExternalMediaIds {
            tmdb: Some(1396),
            imdb: Some("tt0903747".into()),
            tvdb: Some(81189),
        };
        // Exact copy of parent show IDs -> cleared to default!
        let copied = extract_episode_own_ids(
            &json!({ "Tmdb": "1396", "Imdb": "tt0903747", "Tvdb": "81189" }),
            &show_ids,
        );
        assert!(copied.is_empty());

        // Copied show IMDb ID alongside valid episode TVDB ID -> strips colliding IMDb, keeps episode TVDB.
        let partial_copy = extract_episode_own_ids(
            &json!({ "Imdb": "TT0903747", "Tvdb": "349232", "TmdbSeries": "1396" }),
            &show_ids,
        );
        assert_eq!(partial_copy.imdb, None);
        assert_eq!(partial_copy.tvdb, Some(349232));
        assert_eq!(partial_copy.tmdb, None);

        // Distinct episode IDs -> preserved cleanly.
        let valid = extract_episode_own_ids(
            &json!({ "Tmdb": "62085", "Imdb": "tt0959621", "Tvdb": "349232" }),
            &show_ids,
        );
        assert_eq!(valid.tmdb, Some(62085));
        assert_eq!(valid.imdb.as_deref(), Some("tt0959621"));
        assert_eq!(valid.tvdb, Some(349232));
    }
}
