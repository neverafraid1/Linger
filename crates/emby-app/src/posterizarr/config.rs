use emby_core::{
    error::{AppError, AppResult},
    posterizarr::PosterizarrRuntimeConfig,
};
use emby_dto::admin::{PosterizarrConfigView, PosterizarrWsStatus, UpdatePosterizarrConfigPayload};
use reqwest::Url;
use serde::{Deserialize, Serialize};

pub const POSTERIZARR_SETTING_KEY: &str = "linlang_posterizarr_v1";

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct PosterizarrConfig {
    pub enabled: bool,
    pub server_url: String,
    pub api_key: String,
    pub timeout_ms: u64,
    pub auto_dispatch: bool,
    pub dispatch_episodes: bool,
    pub enable_ws_sync: bool,
}

impl Default for PosterizarrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server_url: String::new(),
            api_key: String::new(),
            timeout_ms: 5000,
            auto_dispatch: false,
            dispatch_episodes: false,
            enable_ws_sync: false,
        }
    }
}

impl std::fmt::Debug for PosterizarrConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PosterizarrConfig")
            .field("enabled", &self.enabled)
            .field("auto_dispatch", &self.auto_dispatch)
            .field("dispatch_episodes", &self.dispatch_episodes)
            .field("enable_ws_sync", &self.enable_ws_sync)
            .finish_non_exhaustive()
    }
}

fn normalize(raw: &str) -> AppResult<String> {
    let invalid = || {
        AppError::ValidationError(
            "Expected an HTTP(S) server URL without credentials, query or fragment".into(),
        )
    };
    if raw.chars().any(char::is_control) || raw.contains('\\') {
        return Err(invalid());
    }
    let value = raw.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    let url = Url::parse(value).map_err(|_| invalid())?;
    let (scheme, rest) = value.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split('/').next();
    if !scheme.eq_ignore_ascii_case(url.scheme())
        || !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || authority.is_none_or(|host| host.is_empty() || host.contains('@'))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn origin(url: &str) -> String {
    Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_default()
}

impl PosterizarrConfig {
    pub fn merge_update(&self, patch: UpdatePosterizarrConfigPayload) -> AppResult<Self> {
        let current = origin(&self.server_url);
        if let Some(expected) = patch.expected_server_origin
            && origin(&normalize(&expected)?) != current
        {
            return Err(AppError::Conflict(
                "Server origin changed. Reload before saving.".into(),
            ));
        }
        let server_url = normalize(patch.server_url.as_deref().unwrap_or(&self.server_url))?;
        let enabled = patch.enabled.unwrap_or(self.enabled);
        if enabled && server_url.is_empty() {
            return Err(AppError::ValidationError("ServerUrl is required".into()));
        }
        let mut api_key = if current == origin(&server_url) {
            self.api_key.clone()
        } else {
            String::new()
        };
        if patch.clear_api_key == Some(true) || server_url.is_empty() {
            api_key.clear();
        } else if let Some(value) = patch.api_key.filter(|s| !s.trim().is_empty()) {
            api_key = value;
        }
        if api_key.chars().any(char::is_control) || !api_key.is_ascii() {
            return Err(AppError::ValidationError("Invalid API key".into()));
        }
        Ok(Self {
            server_url,
            enabled,
            api_key,
            timeout_ms: patch
                .timeout_ms
                .unwrap_or(self.timeout_ms)
                .clamp(1000, 30000),
            auto_dispatch: patch.auto_dispatch.unwrap_or(self.auto_dispatch),
            dispatch_episodes: patch.dispatch_episodes.unwrap_or(self.dispatch_episodes),
            enable_ws_sync: patch.enable_ws_sync.unwrap_or(self.enable_ws_sync),
        })
    }

    pub fn ws_enabled(&self) -> bool {
        self.enabled && self.enable_ws_sync
    }

    pub fn to_runtime_config(&self) -> PosterizarrRuntimeConfig {
        PosterizarrRuntimeConfig {
            enabled: self.enabled,
            server_url: self.server_url.clone(),
            api_key: self.api_key.clone(),
            timeout_ms: self.timeout_ms,
            auto_dispatch: self.auto_dispatch,
            dispatch_episodes: self.dispatch_episodes,
        }
    }

    pub fn to_view(
        &self,
        ws_status: PosterizarrWsStatus,
        last_error: Option<String>,
    ) -> PosterizarrConfigView {
        PosterizarrConfigView {
            enabled: self.enabled,
            server_url: self.server_url.clone(),
            has_api_key: !self.api_key.is_empty(),
            timeout_ms: self.timeout_ms,
            auto_dispatch: self.auto_dispatch,
            dispatch_episodes: self.dispatch_episodes,
            enable_ws_sync: self.enable_ws_sync,
            ws_status,
            last_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emby_dto::admin::UpdatePosterizarrConfigPayload as Patch;

    #[test]
    fn validates_authority_and_clamps_timeout() -> AppResult<()> {
        for url in [
            "foo",
            "https:x",
            "file:///a",
            "http://u:p@x",
            "https://@x",
            "http://x\n",
            "http://x/?q",
            "http://x/#fragment",
            "http://x\\a",
        ] {
            assert!(normalize(url).is_err());
        }
        let config = PosterizarrConfig::default().merge_update(Patch {
            server_url: Some("https://EXAMPLE.org:443/base///".into()),
            timeout_ms: Some(1),
            api_key: Some("hidden".into()),
            ..Default::default()
        })?;
        assert_eq!(config.server_url, "https://example.org/base");
        assert_eq!(config.timeout_ms, 1000);
        assert!(!format!("{config:?} {:?}", config.to_runtime_config()).contains("hidden"));
        let same = config.merge_update(Patch {
            expected_server_origin: Some("https://example.org".into()),
            server_url: Some("https://example.org/other".into()),
            timeout_ms: Some(99999),
            ..Default::default()
        })?;
        assert_eq!(same.api_key, "hidden");
        assert_eq!(same.timeout_ms, 30000);
        let other = same.merge_update(Patch {
            server_url: Some("http://example.org".into()),
            ..Default::default()
        })?;
        assert!(other.api_key.is_empty());
        assert!(
            same.merge_update(Patch {
                clear_api_key: Some(true),
                ..Default::default()
            })?
            .api_key
            .is_empty()
        );
        assert!(matches!(
            same.merge_update(Patch {
                expected_server_origin: Some(String::new()),
                ..Default::default()
            }),
            Err(AppError::Conflict(_))
        ));
        Ok(())
    }

    #[test]
    fn dispatch_episodes_defaults_false_for_legacy_json_and_merges_updates() -> AppResult<()> {
        let legacy: PosterizarrConfig = serde_json::from_str(
            r#"{"Enabled":true,"ServerUrl":"https://poster.example","AutoDispatch":true}"#,
        )
        .expect("legacy Posterizarr config JSON must deserialize");
        assert!(!legacy.dispatch_episodes);
        assert!(!legacy.to_runtime_config().dispatch_episodes);
        assert!(
            !legacy
                .to_view(PosterizarrWsStatus::Disabled, None)
                .dispatch_episodes
        );

        let enabled = legacy.merge_update(Patch {
            dispatch_episodes: Some(true),
            ..Default::default()
        })?;
        assert!(enabled.dispatch_episodes);
        assert!(enabled.to_runtime_config().dispatch_episodes);
        assert!(
            enabled
                .to_view(PosterizarrWsStatus::Disabled, None)
                .dispatch_episodes
        );

        let preserved = enabled.merge_update(Patch::default())?;
        assert!(preserved.dispatch_episodes);
        Ok(())
    }
}
