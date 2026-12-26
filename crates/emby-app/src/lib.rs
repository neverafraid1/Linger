//! Application services shared by the server and protocol adapters.
#![recursion_limit = "256"]

pub mod access;
pub mod backup;
pub mod bif;
pub mod cover_generator;
pub mod direct_link;
pub mod emby_migration;
pub mod external_lists;
pub mod http_client;
pub mod image_store;
pub mod item_dto;
pub mod library_helpers;
pub mod metadata_scrape;
pub mod opensubtitles;
pub mod playback_reporting;
pub mod posterizarr;
pub mod resource_ids;
pub mod scrobble;
pub mod smart_collections;
pub mod temp_file;
pub mod track_selection;
pub mod types;
pub mod user_helpers;
pub mod webhooks;
