use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum PosterizarrWsStatus {
    #[default]
    Disabled,
    Disconnected,
    Connecting,
    Connected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PosterizarrConfigView {
    pub enabled: bool,
    pub server_url: String,
    pub has_api_key: bool,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub timeout_ms: u64,
    pub auto_dispatch: bool,
    #[serde(default)]
    pub dispatch_episodes: bool,
    pub enable_ws_sync: bool,
    pub ws_status: PosterizarrWsStatus,
    pub last_error: Option<String>,
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct UpdatePosterizarrConfigPayload {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enabled: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub expected_server_origin: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub server_url: Option<String>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub api_key: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_api_key: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub timeout_ms: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub auto_dispatch: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub dispatch_episodes: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub enable_ws_sync: Option<bool>,
}

impl std::fmt::Debug for UpdatePosterizarrConfigPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdatePosterizarrConfigPayload")
            .finish_non_exhaustive()
    }
}

#[serde_with::skip_serializing_none]
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase", default)]
pub struct PosterizarrTestRequest {
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub server_url: Option<String>,
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub api_key: Option<String>,
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub clear_api_key: Option<bool>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number"))]
    pub timeout_ms: Option<u64>,
}

impl std::fmt::Debug for PosterizarrTestRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PosterizarrTestRequest")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PosterizarrTestResult {
    pub ok: bool,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "PascalCase")]
pub struct PosterizarrLogEntry {
    pub timestamp: DateTime<Utc>,
    pub action: String,
    pub target: String,
    pub outcome: String,
    #[cfg_attr(feature = "ts-bindings", ts(type = "number"))]
    pub latency_ms: u64,
    pub error: Option<String>,
}
