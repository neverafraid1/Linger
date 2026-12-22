//! Trakt & DuckLog (Trakt API v2 compatible) watch-tracking integration.

pub mod client;
pub mod dispatcher;
pub mod provider;
pub mod sync;

pub use client::{DeviceCodeStartDto, DevicePollResultDto, ScrobbleClient, ScrobbleClientError};
pub use dispatcher::{ScrobbleLogEntry, ScrobbleState, start_scrobble_dispatcher};
pub use provider::{
    DUCKLOG_API_BASE_URL, DUCKLOG_AUTH_BASE_URL, DUCKLOG_BUILTIN_CLIENT_ID, ExternalMediaIds,
    ScrobbleEndpointOverride, ScrobbleProvider, ScrobbleRuntimeOverrides, TRAKT_API_BASE_URL,
    TRAKT_AUTH_BASE_URL, TRAKT_BUILTIN_CLIENT_ID,
};
pub use sync::{
    ExportSyncReport, ImportSyncReport, export_user, import_user, run_scheduled_export_provider,
    run_scheduled_import_provider,
};
