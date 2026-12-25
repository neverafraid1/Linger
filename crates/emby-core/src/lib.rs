#![recursion_limit = "256"]

pub mod cache;
pub mod chinese;
pub mod concurrency;
pub mod config;
pub mod cover_generator;
pub mod error;
pub mod jobs;
pub mod library_options;
pub mod media_info;
pub mod playback_reporting;
pub mod posterizarr;
pub mod redaction;
pub mod scrobble;
pub mod state;
pub mod virtual_library;
pub mod webhook;

/// Version embedded by the Docker release build. Local developer images use
/// the explicit `dev` fallback instead of pretending to be a published tag.
pub fn linlang_version() -> &'static str {
    option_env!("LINLANG_VERSION").unwrap_or("dev")
}

/// Source revision embedded by an image build. This is intentionally separate
/// from the public server version so Emby clients continue to receive a
/// conventional version string.
pub fn linlang_build_revision() -> &'static str {
    option_env!("LINLANG_GIT_REVISION").unwrap_or("local")
}
