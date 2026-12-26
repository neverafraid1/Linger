//! Persisted CloudDrive2 integration configuration.

use serde::{Deserialize, Serialize};

/// Key in PostgreSQL `server_settings` storing the JSON-encoded [`CloudDriveConfig`].
pub const CLOUDDRIVE_SETTING_KEY: &str = "linlang_clouddrive_v1";

pub const DEFAULT_PREFETCH_HEAD_MEGABYTES: i32 = 32;
pub const MIN_PREFETCH_HEAD_MEGABYTES: i32 = 1;
pub const MAX_PREFETCH_HEAD_MEGABYTES: i32 = 256;

/// CloudDrive2 connection, sync, and playback-prefetch settings.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct CloudDriveConfig {
    /// CloudDrive2 HTTP/HTTPS base URL, e.g. `http://127.0.0.1:19798`.
    /// Empty disables background monitoring and client calls gracefully.
    pub cloud_drive_url: String,
    /// Preferred CloudDrive2 API token (Bearer token).
    pub api_token: String,
    /// Optional CloudDrive2 account username (fallback when `api_token` is empty).
    pub username: String,
    /// Optional CloudDrive2 account password (fallback when `api_token` is empty).
    pub password: String,
    /// Subscribe to CloudDrive2 file-system change push messages and trigger library updates.
    pub enable_library_refresh: bool,
    /// Warm head/tail on playback start, warm next video at >= 90%, and close reader on stop.
    pub enable_playback_prefetch: bool,
    /// Megabytes prefetched from the start of a file (clamped to `1..=256`, default `32`).
    pub prefetch_head_megabytes: i32,
    /// Multi-line prefix overrides: `<clouddrive_prefix>=><server_prefix>` per line.
    pub path_prefix_overrides: String,
}

impl std::fmt::Debug for CloudDriveConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudDriveConfig")
            .field("cloud_drive_url", &self.redacted_url())
            .field(
                "api_token",
                &if self.api_token.is_empty() { "" } else { "***" },
            )
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() { "" } else { "***" },
            )
            .field("enable_library_refresh", &self.enable_library_refresh)
            .field("enable_playback_prefetch", &self.enable_playback_prefetch)
            .field("prefetch_head_megabytes", &self.prefetch_head_megabytes)
            .field("path_prefix_overrides", &self.path_prefix_overrides)
            .finish()
    }
}

impl Default for CloudDriveConfig {
    fn default() -> Self {
        Self {
            cloud_drive_url: String::new(),
            api_token: String::new(),
            username: String::new(),
            password: String::new(),
            enable_library_refresh: true,
            enable_playback_prefetch: false,
            prefetch_head_megabytes: DEFAULT_PREFETCH_HEAD_MEGABYTES,
            path_prefix_overrides: String::new(),
        }
    }
}

impl CloudDriveConfig {
    pub fn sanitized(mut self) -> Self {
        self.cloud_drive_url = self
            .cloud_drive_url
            .trim()
            .trim_end_matches('/')
            .to_string();
        self.api_token = self.api_token.trim().to_string();
        self.username = self.username.trim().to_string();
        self.prefetch_head_megabytes = self
            .prefetch_head_megabytes
            .clamp(MIN_PREFETCH_HEAD_MEGABYTES, MAX_PREFETCH_HEAD_MEGABYTES);
        self.path_prefix_overrides = self.path_prefix_overrides.trim().to_string();
        self
    }

    pub fn from_json_str(raw: &str) -> Self {
        serde_json::from_str::<Self>(raw)
            .unwrap_or_default()
            .sanitized()
    }

    pub fn is_configured(&self) -> bool {
        !self.cloud_drive_url.trim().is_empty()
    }

    pub fn normalized_url(&self) -> Result<String, String> {
        Self::normalize_endpoint(&self.cloud_drive_url)
    }

    pub(crate) fn normalize_endpoint(url: &str) -> Result<String, String> {
        let trimmed = url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("CloudDrive2 URL is not configured.".into());
        }
        let parsed = reqwest::Url::parse(trimmed)
            .map_err(|error| format!("Invalid CloudDrive2 URL: {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("CloudDrive2 URL must use http:// or https://.".into());
        }
        if parsed.host_str().is_none() {
            return Err("CloudDrive2 URL must include a host.".into());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("CloudDrive2 URL must not contain embedded username or password.".into());
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("CloudDrive2 URL must not contain query parameters or fragments.".into());
        }
        Ok(trimmed.to_string())
    }

    /// Returns a display/log-safe URL stripped of any userinfo, query, or fragment.
    pub fn redacted_url(&self) -> String {
        let trimmed = self.cloud_drive_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        let Ok(mut parsed) = reqwest::Url::parse(trimmed) else {
            return "<invalid-url>".into();
        };
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        parsed.as_str().trim_end_matches('/').to_string()
    }

    /// Normalized `(scheme, host, effective_port)` origin for detecting endpoint switches.
    pub fn url_origin(&self) -> Option<(String, String, Option<u16>)> {
        let parsed = reqwest::Url::parse(self.cloud_drive_url.trim()).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        Some((
            parsed.scheme().to_ascii_lowercase(),
            host,
            parsed.port_or_known_default(),
        ))
    }

    /// Connection target identity used to decide when prefetch state must be isolated on reload.
    pub fn connection_identity(&self) -> ConnectionIdentity {
        (
            self.url_origin(),
            self.redacted_url(),
            self.path_prefix_overrides.clone(),
        )
    }
}

pub type ConnectionIdentity = (Option<(String, String, Option<u16>)>, String, String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_trims_url_and_clamps_prefetch_mb() {
        let cfg = CloudDriveConfig {
            cloud_drive_url: "  http://127.0.0.1:19798/  ".into(),
            api_token: "  tok_abc  ".into(),
            username: "  alice  ".into(),
            password: "secret".into(),
            enable_library_refresh: true,
            enable_playback_prefetch: true,
            prefetch_head_megabytes: 999,
            path_prefix_overrides: " /CloudNAS => /media \n".into(),
        }
        .sanitized();

        assert_eq!(cfg.cloud_drive_url, "http://127.0.0.1:19798");
        assert_eq!(cfg.api_token, "tok_abc");
        assert_eq!(cfg.username, "alice");
        assert_eq!(cfg.password, "secret");
        assert_eq!(cfg.prefetch_head_megabytes, MAX_PREFETCH_HEAD_MEGABYTES);
        assert!(cfg.is_configured());

        let low = CloudDriveConfig {
            prefetch_head_megabytes: 0,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(low.prefetch_head_megabytes, MIN_PREFETCH_HEAD_MEGABYTES);
        assert!(!low.is_configured());
    }

    #[test]
    fn normalized_url_accepts_http_and_https_and_rejects_other_schemes() {
        let http = CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798/".into(),
            ..Default::default()
        };
        assert_eq!(http.normalized_url().unwrap(), "http://127.0.0.1:19798");

        let https = CloudDriveConfig {
            cloud_drive_url: "https://cd2.example.com:443///".into(),
            ..Default::default()
        };
        assert_eq!(
            https.normalized_url().unwrap(),
            "https://cd2.example.com:443"
        );

        let bad = CloudDriveConfig {
            cloud_drive_url: "ftp://127.0.0.1:19798".into(),
            ..Default::default()
        };
        assert!(bad.normalized_url().is_err());

        let empty = CloudDriveConfig::default();
        assert!(empty.normalized_url().is_err());
        assert!(!empty.enable_playback_prefetch);
    }

    #[test]
    fn debug_redacts_api_token_and_password() {
        let cfg = CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798".into(),
            api_token: "super-secret-token".into(),
            username: "alice".into(),
            password: "super-secret-password".into(),
            ..Default::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-password"));
    }

    #[test]
    fn from_json_str_falls_back_to_default_on_malformed_input() {
        let cfg = CloudDriveConfig::from_json_str("{not json");
        assert_eq!(cfg, CloudDriveConfig::default());
        assert_eq!(cfg.prefetch_head_megabytes, 32);
    }

    #[test]
    fn normalized_url_rejects_userinfo_query_and_fragment() {
        for bad in [
            "http://user:pass@127.0.0.1:19798",
            "http://user@127.0.0.1:19798",
            "http://127.0.0.1:19798?token=secret",
            "http://127.0.0.1:19798#frag",
        ] {
            let cfg = CloudDriveConfig {
                cloud_drive_url: bad.into(),
                ..Default::default()
            };
            assert!(
                cfg.normalized_url().is_err(),
                "expected URL with credentials/query/fragment to be rejected: {bad}"
            );
        }
    }
}
