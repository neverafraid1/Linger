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

    /// Authenticated GET budget (requests per 5 minutes).
    pub fn get_rate_limit_per_5min(self) -> u32 {
        match self {
            Self::Trakt => 500,
            Self::DuckLog => 1000,
        }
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

#[derive(Debug, Clone, Default)]
pub struct ScrobbleRuntimeOverrides {
    pub endpoints: HashMap<ScrobbleProvider, ScrobbleEndpointOverride>,
    pub write_spacing: Option<Duration>,
    pub device_code_spacing: Option<Duration>,
}

impl ScrobbleRuntimeOverrides {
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
        let Some(map) = value.as_object() else {
            return Self::default();
        };
        let mut out = Self::default();
        for (key, val) in map {
            match key.trim().to_ascii_lowercase().as_str() {
                "tmdb" if out.tmdb.is_none() => {
                    out.tmdb = parse_positive_u64(val);
                }
                "tvdb" if out.tvdb.is_none() => {
                    out.tvdb = parse_positive_u64(val);
                }
                "imdb" if out.imdb.is_none() => {
                    out.imdb = parse_non_empty_string(val);
                }
                _ => {}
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
    let Some(map) = episode_provider_ids.as_object() else {
        return ExternalMediaIds::default();
    };
    let mut out = ExternalMediaIds::default();
    for (key, val) in map {
        match key.trim().to_ascii_lowercase().as_str() {
            "tmdbseries" if out.tmdb.is_none() => {
                out.tmdb = parse_positive_u64(val);
            }
            "tvdbseries" if out.tvdb.is_none() => {
                out.tvdb = parse_positive_u64(val);
            }
            "imdbseries" if out.imdb.is_none() => {
                out.imdb = parse_non_empty_string(val);
            }
            _ => {}
        }
    }
    out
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
        assert_eq!(ScrobbleProvider::Trakt.get_rate_limit_per_5min(), 500);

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
        assert_eq!(ScrobbleProvider::DuckLog.get_rate_limit_per_5min(), 1000);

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
        let ep = json!({"TmdbSeries": "9999", "Tmdb": "62086"});
        let resolved = resolve_episode_series_ids(Some(&series), &ep);
        assert_eq!(resolved.tmdb, Some(1396));

        let fallback = resolve_episode_series_ids(Some(&json!({})), &ep);
        assert_eq!(fallback.tmdb, Some(9999));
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
}
