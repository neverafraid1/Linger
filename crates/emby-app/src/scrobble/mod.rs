//! Trakt & DuckLog (Trakt API v2 compatible) watch-tracking integration.

pub mod client;
pub mod dispatcher;
mod history;
mod matching;
pub mod media_specs;
mod oauth;
pub mod provider;
mod rate_limit;
mod response;
mod state;
pub mod sync;

pub use client::{DeviceCodeStartDto, DevicePollResultDto, ScrobbleClient, ScrobbleClientError};
pub use dispatcher::start_scrobble_dispatcher;
pub use history::EpisodeHistoryEntry;
pub use media_specs::{TraktCollectionMediaSpecs, extract_trakt_media_specs};
pub use provider::{
    DEFAULT_LIBRARY_SYNC_DEBOUNCE, DUCKLOG_API_BASE_URL, DUCKLOG_AUTH_BASE_URL,
    DUCKLOG_BUILTIN_CLIENT_ID, ExternalMediaIds, MAX_EPISODE_RANGE_SPAN, ScrobbleEndpointOverride,
    ScrobbleProvider, ScrobbleRuntimeOverrides, TRAKT_API_BASE_URL, TRAKT_AUTH_BASE_URL,
    TRAKT_BUILTIN_CLIENT_ID, extract_episode_own_ids, resolve_episode_range_end,
};
pub use state::{ScrobbleLogEntry, ScrobbleState};
pub use sync::{
    ExportSyncReport, ImportSyncReport, SyncDirection, export_user, import_newly_identified_items,
    import_user, run_scheduled_provider_sync,
};
