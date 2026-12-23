#![recursion_limit = "256"]

pub mod bif;
pub mod localization_data;
pub(crate) mod media_io;
pub mod middleware;
pub mod opensubtitles;
pub mod playback_reporting;
pub mod query;
pub mod resource_ids;
pub mod router;
pub mod routes;
pub mod scrobble;
pub mod state;
pub mod webhooks;
