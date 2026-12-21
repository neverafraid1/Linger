pub mod cache;
pub mod concurrency;
pub mod config;
pub mod error;
pub mod state;

/// Version embedded by the Docker release build. Local developer images use
/// the explicit `dev` fallback instead of pretending to be a published tag.
pub fn linger_version() -> &'static str {
    option_env!("LINGER_VERSION").unwrap_or("dev")
}

/// Source revision embedded by an image build. This is intentionally separate
/// from the public server version so Emby clients continue to receive a
/// conventional version string.
pub fn linger_build_revision() -> &'static str {
    option_env!("LINGER_GIT_REVISION").unwrap_or("local")
}
