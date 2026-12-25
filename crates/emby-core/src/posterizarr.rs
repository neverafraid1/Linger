#[derive(Clone, Default)]
pub struct PosterizarrRuntimeConfig {
    pub enabled: bool,
    pub server_url: String,
    pub api_key: String,
    pub timeout_ms: u64,
    pub auto_dispatch: bool,
    pub dispatch_episodes: bool,
}

impl std::fmt::Debug for PosterizarrRuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PosterizarrRuntimeConfig")
            .field("enabled", &self.enabled)
            .field("auto_dispatch", &self.auto_dispatch)
            .field("dispatch_episodes", &self.dispatch_episodes)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct PosterizarrDispatchEvent {
    pub item_id: i64,
    pub entity_id: i64,
    pub library_id: i64,
    pub item_type: String,
    pub force: bool,
}
