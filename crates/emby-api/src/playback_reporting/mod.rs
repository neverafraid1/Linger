//! Built-in Playback Reporting engine: live session duration/pause tracker,
//! configuration state, and background PostgreSQL persistence worker.

pub mod tracker;

pub use tracker::{ActivePlaybackTracker, PlaybackReportingState, start_playback_reporting_worker};
