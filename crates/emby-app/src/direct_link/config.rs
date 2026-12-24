use std::collections::HashMap;
use std::fmt;

use emby_core::error::{AppError, AppResult};
use emby_dto::admin::{
    DirectLinkConfigView, DirectLinkNetworkPolicy, UpdateDirectLinkConfigPayload,
};
use reqwest::Url;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

pub const DIRECT_LINK_SETTING_KEY: &str = "linlang_direct_link_v1";

/// Persist the full configuration only in server settings. Use to_view for admin responses.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DirectLinkConfig {
    pub enabled: bool,
    pub resolver_url: String,
    pub auth_token: String,
    pub custom_headers: HashMap<String, String>,
    pub timeout_ms: u64,
    pub default_cache_ttl_seconds: u64,
    pub max_cache_ttl_seconds: u64,
    pub network_policy: DirectLinkNetworkPolicy,
    pub enable_for_download: bool,
    pub allow_fallback: bool,
    pub library_ids: Vec<i64>,
    pub path_prefixes: Vec<String>,
}

impl Default for DirectLinkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            resolver_url: String::new(),
            auth_token: String::new(),
            custom_headers: HashMap::new(),
            timeout_ms: 3000,
            default_cache_ttl_seconds: 300,
            max_cache_ttl_seconds: 3600,
            network_policy: DirectLinkNetworkPolicy::WanOnly,
            enable_for_download: true,
            allow_fallback: true,
            library_ids: Vec::new(),
            path_prefixes: Vec::new(),
        }
    }
}

impl fmt::Debug for DirectLinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectLinkConfig")
            .field("enabled", &self.enabled)
            .field("resolver_url", &self.redacted_url())
            .finish_non_exhaustive()
    }
}

impl DirectLinkConfig {
    pub fn parse_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str::<Self>(raw).map(Self::sanitized)
    }

    pub fn from_json_str(raw: &str) -> Self {
        Self::parse_json_str(raw).unwrap_or_default()
    }

    pub fn resolver_origin(&self) -> String {
        http_url(&self.resolver_url)
            .ok()
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default()
    }

    pub fn sanitized(mut self) -> Self {
        // Preserve control characters for validation, including trailing CR/LF.
        self.resolver_url = self.resolver_url.trim_matches(' ').to_owned();
        self.auth_token = self.auth_token.trim_matches(' ').to_owned();
        self.timeout_ms = self.timeout_ms.clamp(500, 15_000);
        self.default_cache_ttl_seconds = self.default_cache_ttl_seconds.min(86_400);
        if self.max_cache_ttl_seconds != 0 {
            self.max_cache_ttl_seconds = self
                .max_cache_ttl_seconds
                .clamp(self.default_cache_ttl_seconds, 86_400);
        }
        self.path_prefixes = self
            .path_prefixes
            .into_iter()
            .map(|prefix| prefix.trim().replace('\\', "/"))
            .filter(|prefix| !prefix.is_empty())
            .collect();
        self
    }

    pub fn merge_update(&self, patch: UpdateDirectLinkConfigPayload) -> AppResult<Self> {
        if let Some(expected) = patch.expected_resolver_origin.as_deref().map(str::trim) {
            let current = self.resolver_origin();
            let matches = if expected.is_empty() {
                current.is_empty()
            } else {
                http_url(expected).is_ok_and(|url| url.origin().ascii_serialization() == current)
            };
            if !matches {
                return Err(AppError::Conflict(
                    "Direct-link resolver origin has changed on the server; \
                     refresh and reconcile before saving"
                        .into(),
                ));
            }
        }
        self.merge_fields(patch).map_err(AppError::ValidationError)
    }

    fn merge_fields(&self, patch: UpdateDirectLinkConfigPayload) -> Result<Self, String> {
        let enabled = patch.enabled.unwrap_or(self.enabled);
        let resolver_url = patch
            .resolver_url
            .as_deref()
            .unwrap_or(&self.resolver_url)
            .trim_matches(' ');
        let origin = if enabled || !resolver_url.is_empty() {
            Some(http_url(resolver_url)?.origin())
        } else {
            None
        };
        let same_origin = origin == http_url(&self.resolver_url).ok().map(|url| url.origin());
        let next = Self {
            enabled,
            resolver_url: resolver_url.to_owned(),
            auth_token: merge_secret(
                &self.auth_token,
                patch.auth_token,
                patch.clear_auth_token,
                same_origin,
            ),
            custom_headers: merge_secret(
                &self.custom_headers,
                patch.custom_headers,
                patch.clear_custom_headers,
                same_origin,
            ),
            timeout_ms: patch.timeout_ms.unwrap_or(self.timeout_ms),
            default_cache_ttl_seconds: patch
                .default_cache_ttl_seconds
                .unwrap_or(self.default_cache_ttl_seconds),
            max_cache_ttl_seconds: patch
                .max_cache_ttl_seconds
                .unwrap_or(self.max_cache_ttl_seconds),
            network_policy: patch.network_policy.unwrap_or(self.network_policy),
            enable_for_download: patch
                .enable_for_download
                .unwrap_or(self.enable_for_download),
            allow_fallback: patch.allow_fallback.unwrap_or(self.allow_fallback),
            library_ids: match patch.library_ids {
                Some(ids) => ids
                    .iter()
                    .map(|id| id.trim().parse::<i64>().map_err(|_| "Invalid library ID"))
                    .collect::<Result<_, _>>()?,
                None => self.library_ids.clone(),
            },
            path_prefixes: patch
                .path_prefixes
                .unwrap_or_else(|| self.path_prefixes.clone()),
        }
        .sanitized();
        next.request_headers()?;
        Ok(next)
    }

    fn redacted_url(&self) -> String {
        if http_url(&self.resolver_url).is_err() {
            return String::new();
        }
        self.resolver_url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    pub fn to_view(&self, cache_entry_count: usize) -> DirectLinkConfigView {
        let mut custom_header_names: Vec<_> = self.custom_headers.keys().cloned().collect();
        custom_header_names.sort_unstable();
        DirectLinkConfigView {
            enabled: self.enabled,
            resolver_url: self.redacted_url(),
            has_auth_token: !self.auth_token.is_empty(),
            has_custom_headers: !self.custom_headers.is_empty(),
            custom_header_names,
            timeout_ms: self.timeout_ms,
            default_cache_ttl_seconds: self.default_cache_ttl_seconds,
            max_cache_ttl_seconds: self.max_cache_ttl_seconds,
            network_policy: self.network_policy,
            enable_for_download: self.enable_for_download,
            allow_fallback: self.allow_fallback,
            library_ids: self.library_ids.iter().map(i64::to_string).collect(),
            path_prefixes: self.path_prefixes.clone(),
            cache_entry_count,
        }
    }

    pub fn matches_scope(
        &self,
        library_id: Option<i64>,
        path: &str,
        is_lan: bool,
        is_download: bool,
    ) -> bool {
        let in_library = self.library_ids.is_empty()
            || library_id.is_some_and(|id| self.library_ids.contains(&id));
        if !self.enabled
            || !in_library
            || (is_lan && self.network_policy == DirectLinkNetworkPolicy::WanOnly)
            || (is_download && !self.enable_for_download)
        {
            return false;
        }
        if self.path_prefixes.is_empty() {
            return true;
        }
        let path = path.replace('\\', "/");
        self.path_prefixes.iter().any(|prefix| {
            path.strip_prefix(prefix.trim_end_matches('/'))
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        })
    }

    pub(super) fn request_headers(&self) -> Result<HeaderMap, String> {
        let mut headers = checked_headers(&self.custom_headers, false)?;
        for name in [CONTENT_TYPE, ACCEPT] {
            headers
                .try_insert(name, HeaderValue::from_static("application/json"))
                .map_err(|_| "Too many resolver headers")?;
        }
        if self.auth_token.contains(char::is_control) {
            return Err("Invalid resolver authentication token".into());
        }
        if !self.auth_token.is_empty() && !headers.contains_key(AUTHORIZATION) {
            let mut bearer = HeaderValue::from_str(&format!("Bearer {}", self.auth_token))
                .map_err(|_| "Invalid resolver authentication token")?;
            bearer.set_sensitive(true);
            headers
                .try_insert(AUTHORIZATION, bearer)
                .map_err(|_| "Too many resolver headers")?;
        }
        Ok(headers)
    }
}

fn merge_secret<T: Clone + Default>(
    stored: &T,
    supplied: Option<T>,
    clear: Option<bool>,
    same_origin: bool,
) -> T {
    if clear == Some(true) {
        return T::default();
    }
    match supplied {
        Some(value) => value,
        None if same_origin => stored.clone(),
        None => T::default(),
    }
}

pub(super) fn http_url(raw: &str) -> Result<Url, String> {
    // The URL parser otherwise repairs empty authorities and discards CR/LF.
    let Some((scheme, authority)) = raw.split_once("://") else {
        return Err("Expected an absolute HTTP or HTTPS URL".into());
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.starts_with(['/', '\\'])
        || raw.contains(char::is_control)
        || raw.trim() != raw
    {
        return Err("Invalid HTTP or HTTPS URL".into());
    }
    crate::webhooks::validate_webhook_url(raw)
}

pub(super) fn checked_headers(
    headers: &HashMap<String, String>,
    redirect: bool,
) -> Result<HeaderMap, String> {
    let mut checked = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "Invalid header name")?;
        match name.as_str() {
            "host" | "content-length" | "transfer-encoding" | "connection" => {
                return Err("Forbidden transport header".into());
            }
            "location" | "set-cookie" | "cache-control" | "referrer-policy" if redirect => {
                return Err("Forbidden redirect header".into());
            }
            _ => {}
        }
        if value.contains(char::is_control) {
            return Err("Invalid header value".into());
        }
        let mut value = HeaderValue::from_str(value).map_err(|_| "Invalid header value")?;
        value.set_sensitive(true);
        if checked
            .try_insert(name, value)
            .map_err(|_| "Too many headers")?
            .is_some()
        {
            return Err("Duplicate header name".into());
        }
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> DirectLinkConfig {
        DirectLinkConfig {
            enabled: true,
            resolver_url: "http://127.0.0.1:8097/resolve?opaque=resolver-secret".into(),
            auth_token: "bearer-secret".into(),
            custom_headers: HashMap::from([
                ("X-Z".into(), "header-secret".into()),
                ("X-A".into(), "other-secret".into()),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn persisted_defaults_limits_and_redacted_views() {
        assert!(DirectLinkConfig::parse_json_str("{").is_err());
        let defaults = DirectLinkConfig::from_json_str("{");
        assert!(!defaults.enabled);
        assert!(defaults.enable_for_download && defaults.allow_fallback);
        assert_eq!(defaults.network_policy, DirectLinkNetworkPolicy::WanOnly);
        assert_eq!(defaults.timeout_ms, 3000);
        assert_eq!(defaults.default_cache_ttl_seconds, 300);
        assert_eq!(defaults.max_cache_ttl_seconds, 3600);

        let config = configured()
            .merge_update(UpdateDirectLinkConfigPayload {
                timeout_ms: Some(1),
                default_cache_ttl_seconds: Some(99_999),
                max_cache_ttl_seconds: Some(10),
                library_ids: Some(vec!["42".into()]),
                ..Default::default()
            })
            .unwrap();
        let stored = serde_json::to_string(&config).unwrap();
        assert_eq!(DirectLinkConfig::from_json_str(&stored), config);
        let view = config.to_view(4);
        assert_eq!(view.timeout_ms, 500);
        assert_eq!(view.default_cache_ttl_seconds, 86_400);
        assert_eq!(view.max_cache_ttl_seconds, 86_400);
        assert_eq!(view.library_ids, ["42"]);
        assert_eq!(view.cache_entry_count, 4);
        assert!(view.has_auth_token && view.has_custom_headers);
        assert_eq!(view.custom_header_names, ["X-A", "X-Z"]);
        assert_eq!(view.resolver_url, "http://127.0.0.1:8097/resolve");
        assert!(!format!("{config:?}{view:?}").contains("secret"));

        let disabled_cache = config
            .merge_update(UpdateDirectLinkConfigPayload {
                timeout_ms: Some(u64::MAX),
                max_cache_ttl_seconds: Some(0),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(disabled_cache.timeout_ms, 15_000);
        assert_eq!(disabled_cache.max_cache_ttl_seconds, 0);
    }

    #[test]
    fn expected_origin_guards_initial_setup_and_credential_updates() {
        let empty = DirectLinkConfig::default();
        let patch = |expected: &str| UpdateDirectLinkConfigPayload {
            expected_resolver_origin: Some(expected.into()),
            auth_token: Some("replacement".into()),
            ..Default::default()
        };
        assert_eq!(empty.resolver_origin(), "");
        let config = empty
            .merge_update(UpdateDirectLinkConfigPayload {
                resolver_url: Some("https://RESOLVER.example/path?opaque=secret".into()),
                auth_token: None,
                ..patch("")
            })
            .unwrap();
        assert_eq!(config.resolver_origin(), "https://resolver.example");
        let same = config
            .merge_update(patch(" https://Resolver.example:443 "))
            .unwrap();
        assert_eq!(same.auth_token, "replacement");
        for (current, expected) in [
            (&empty, "invalid"),
            (&empty, "https://resolver.example"),
            (&config, ""),
            (&config, "https://other.example"),
            (&config, "https://resolver.example:9443"),
        ] {
            assert!(matches!(
                current.merge_update(patch(expected)),
                Err(AppError::Conflict(_))
            ));
        }
    }

    #[test]
    fn validates_resolver_url_and_library_ids() {
        for (url, valid) in [
            ("http://127.0.0.1:8097/resolve", true),
            ("https://192.168.1.42:9090/local", true),
            ("http://[::1]:8080/", true),
            ("", false),
            ("http://", false),
            ("https:///resolve", false),
            ("file:///etc/passwd", false),
            ("javascript:alert(1)", false),
            ("https://host/\r\nX-Test: bad", false),
        ] {
            let patch = UpdateDirectLinkConfigPayload {
                enabled: Some(true),
                resolver_url: Some(url.into()),
                ..Default::default()
            };
            assert_eq!(
                DirectLinkConfig::default().merge_update(patch).is_ok(),
                valid
            );
        }
        let patch = UpdateDirectLinkConfigPayload {
            library_ids: Some(vec!["invalid".into()]),
            ..Default::default()
        };
        assert!(configured().merge_update(patch).is_err());
    }

    #[test]
    fn origin_uses_normalized_host_and_effective_port() {
        let original = DirectLinkConfig {
            resolver_url: "https://RESOLVER.example.com/path".into(),
            ..configured()
        };
        let same = original
            .merge_update(UpdateDirectLinkConfigPayload {
                resolver_url: Some("https://resolver.example.com:443/new".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(same.auth_token, original.auth_token);
        assert_eq!(same.custom_headers, original.custom_headers);
        let headers = HashMap::from([("X-New".into(), "replacement".into())]);
        let changed = same
            .merge_update(UpdateDirectLinkConfigPayload {
                resolver_url: Some("https://other.example.com".into()),
                custom_headers: Some(headers.clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(changed.custom_headers, headers);
        assert!(changed.auth_token.is_empty());
    }

    #[test]
    fn secrets_follow_the_origin_and_explicit_updates() {
        let original = configured();
        let same = original
            .merge_update(UpdateDirectLinkConfigPayload {
                resolver_url: Some("http://127.0.0.1:8097/new?opaque=value".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(same.auth_token, original.auth_token);
        assert_eq!(same.custom_headers, original.custom_headers);
        for url in [
            "http://localhost:8097/resolve",
            "http://127.0.0.1:8098/resolve",
            "https://127.0.0.1:8097/resolve",
        ] {
            let changed = original
                .merge_update(UpdateDirectLinkConfigPayload {
                    resolver_url: Some(url.into()),
                    ..Default::default()
                })
                .unwrap();
            assert!(changed.auth_token.is_empty() && changed.custom_headers.is_empty());
        }
        let replacement = original
            .merge_update(UpdateDirectLinkConfigPayload {
                resolver_url: Some("https://new.example.com/resolve".into()),
                auth_token: Some("new-token".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(replacement.auth_token, "new-token");
        assert!(replacement.custom_headers.is_empty());
        let cleared = original
            .merge_update(UpdateDirectLinkConfigPayload {
                clear_auth_token: Some(true),
                clear_custom_headers: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(cleared.auth_token.is_empty() && cleared.custom_headers.is_empty());
    }

    #[test]
    fn rejects_unsafe_request_headers_before_trimming() {
        for (name, value) in [
            ("hOsT", "server"),
            ("Content-Length", "20"),
            ("Transfer-Encoding", "chunked"),
            ("Connection", "close"),
            ("", "empty"),
            ("bad name", "invalid"),
            ("X-Test\r\n", "invalid"),
            ("X-Test", "secret\r\n"),
            ("X-Test", "secret\r\nOther: value"),
        ] {
            let patch = UpdateDirectLinkConfigPayload {
                custom_headers: Some(HashMap::from([(name.into(), value.into())])),
                ..Default::default()
            };
            let error = configured().merge_update(patch).unwrap_err();
            assert!(!error.to_string().contains("secret"));
        }
        let patch = UpdateDirectLinkConfigPayload {
            auth_token: Some("secret\r\n".into()),
            ..Default::default()
        };
        assert!(configured().merge_update(patch).is_err());
        let duplicate = UpdateDirectLinkConfigPayload {
            custom_headers: Some(HashMap::from([
                ("X-Test".into(), "first".into()),
                ("x-test".into(), "second".into()),
            ])),
            ..Default::default()
        };
        assert!(configured().merge_update(duplicate).is_err());
    }

    #[test]
    fn scope_respects_network_library_path_boundaries_and_downloads() {
        let mut config = DirectLinkConfig {
            library_ids: vec![42],
            path_prefixes: vec!["  /media/  ".into(), r"C:\Movies".into(), " ".into()],
            ..configured()
        }
        .sanitized();
        assert!(config.matches_scope(Some(42), "/media/a.mkv", false, true));
        assert!(config.matches_scope(Some(42), "/media", false, false));
        assert!(config.matches_scope(Some(42), r"C:\Movies\a.mkv", false, false));
        assert!(!config.matches_scope(Some(42), "/media2/a.mkv", false, false));
        assert!(!config.matches_scope(Some(42), "/media/a.mkv", true, false));
        assert!(!config.matches_scope(Some(9), "/media/a.mkv", false, false));
        assert!(!config.matches_scope(None, "/media/a.mkv", false, false));
        config.network_policy = DirectLinkNetworkPolicy::All;
        config.enable_for_download = false;
        assert!(config.matches_scope(Some(42), "C:/Movies/a.mkv", true, false));
        assert!(!config.matches_scope(Some(42), "/media/a.mkv", true, true));
        config.path_prefixes.clear();
        config.library_ids.clear();
        assert!(config.matches_scope(None, "/any/path", true, false));
    }
}
