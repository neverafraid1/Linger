use serde_json::{Map, Value};

pub mod access;
pub mod activity;
pub mod backup;
pub mod browse;
pub mod clouddrive;
pub mod collections;
pub mod cover_generator;
pub mod devices;
pub mod direct_link;
pub mod display;
pub mod emby_migration;
pub mod encoding;
pub mod enhancements;
pub mod environment;
pub mod external_lists;
pub mod images;
pub mod items;
pub mod library;
pub mod media_info;
pub mod metadata;
pub mod misc;
pub mod notifications;
pub mod playback_reporting;
pub mod playlists;
pub mod posterizarr;
pub mod range;
pub mod scrobble;
pub mod sessions;
pub mod setup;
pub mod streaming;
pub mod subtitles;
pub mod system;
pub mod taxonomy;
pub mod users;
pub mod videos;
pub mod views;
pub mod virtual_libraries;
pub mod websocket;

/// Preserve existing fields and normalize any non-object value to an empty map.
fn ensure_json_object(value: &mut Value) -> &mut Map<String, Value> {
    loop {
        match value {
            Value::Object(object) => return object,
            _ => *value = Value::Object(Map::new()),
        }
    }
}
