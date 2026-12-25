//! Trakt & DuckLog (Trakt API v2 compatible) watch-tracking integration.

pub mod client;
pub mod dispatcher;
pub mod media_specs;
pub mod provider;
pub mod sync;

pub use client::{DeviceCodeStartDto, DevicePollResultDto, ScrobbleClient, ScrobbleClientError};
pub use dispatcher::{
    EpisodeHistoryEntry, ScrobbleLogEntry, ScrobbleState, start_scrobble_dispatcher,
};
pub use media_specs::{TraktCollectionMediaSpecs, extract_trakt_media_specs};
pub use provider::{
    DEFAULT_LIBRARY_SYNC_DEBOUNCE, DUCKLOG_API_BASE_URL, DUCKLOG_AUTH_BASE_URL,
    DUCKLOG_BUILTIN_CLIENT_ID, ExternalMediaIds, MAX_EPISODE_RANGE_SPAN, ScrobbleEndpointOverride,
    ScrobbleProvider, ScrobbleRuntimeOverrides, TRAKT_API_BASE_URL, TRAKT_AUTH_BASE_URL,
    TRAKT_BUILTIN_CLIENT_ID, extract_episode_own_ids, resolve_episode_range_end,
};
pub use sync::{
    ExportSyncReport, ImportSyncReport, export_user, import_newly_identified_items, import_user,
    run_scheduled_export_provider, run_scheduled_import_provider,
};
