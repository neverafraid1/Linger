use emby_core::{error::AppError, state::AppState};
use tokio::sync::RwLock;

struct CachedHttpClient {
    proxy: Option<String>,
    client: reqwest::Client,
}

#[derive(Debug)]
pub enum ProxyClientBuildError {
    InvalidProxy(String),
    Build(String),
}

impl From<ProxyClientBuildError> for AppError {
    fn from(error: ProxyClientBuildError) -> Self {
        match error {
            ProxyClientBuildError::InvalidProxy(msg) => AppError::ValidationError(msg),
            ProxyClientBuildError::Build(msg) => AppError::InternalError(msg),
        }
    }
}

#[derive(Default)]
pub struct ProxyHttpClientCache {
    cached: RwLock<Option<CachedHttpClient>>,
}

impl ProxyHttpClientCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_or_build(
        &self,
        state: &AppState,
        configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<reqwest::Client, ProxyClientBuildError> {
        let proxy = state
            .runtime_config
            .read()
            .await
            .http_proxy
            .clone()
            .filter(|p| !p.trim().is_empty());
        {
            let cached = self.cached.read().await;
            if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
                return Ok(entry.client.clone());
            }
        }
        let mut cached = self.cached.write().await;
        if let Some(entry) = cached.as_ref().filter(|entry| entry.proxy == proxy) {
            return Ok(entry.client.clone());
        }
        let mut builder = configure(reqwest::Client::builder());
        if let Some(proxy_url) = proxy.as_deref() {
            let proxy_cfg = reqwest::Proxy::all(proxy_url).map_err(|error| {
                ProxyClientBuildError::InvalidProxy(format!("Invalid proxy URL: {error}"))
            })?;
            builder = builder.proxy(proxy_cfg);
        }
        let client = builder.build().map_err(|error| {
            ProxyClientBuildError::Build(format!("Failed to build HTTP client: {error}"))
        })?;
        *cached = Some(CachedHttpClient {
            proxy,
            client: client.clone(),
        });
        Ok(client)
    }
}
