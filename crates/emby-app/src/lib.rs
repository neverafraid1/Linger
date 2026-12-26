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

#[cfg(test)]
pub(crate) fn sample_media_row(
    is_locked: bool,
    locked_fields: serde_json::Value,
    extra_data: serde_json::Value,
) -> emby_db::models::MediaItemRow {
    let now = chrono::Utc::now();
    emby_db::models::MediaItemRow {
        id: 1,
        entity_id: 1,
        presentation_id: 1,
        guid: None,
        etag: None,
        name: "Sample".into(),
        original_title: None,
        sort_name: None,
        r#type: "Movie".into(),
        parent_id: None,
        library_id: 1,
        path: None,
        strm_target: None,
        overview: None,
        tagline: None,
        production_year: Some(2024),
        community_rating: None,
        official_rating: None,
        premiere_date: None,
        end_date: None,
        date_created: now,
        date_modified: None,
        run_time_ticks: None,
        media_source_run_time_ticks: None,
        container: None,
        size: None,
        width: None,
        height: None,
        video_codec: None,
        audio_codec: None,
        average_frame_rate: None,
        is_folder: false,
        is_locked,
        locked_fields,
        index_number: None,
        parent_index_number: None,
        series_id: None,
        season_id: None,
        provider_ids: serde_json::json!({}),
        media_streams: serde_json::json!([]),
        media_sources: serde_json::json!([]),
        image_tags: serde_json::json!({}),
        backdrop_image_tags: serde_json::json!([]),
        people: serde_json::json!([]),
        genres: serde_json::json!([]),
        studios: serde_json::json!([]),
        tags: serde_json::json!([]),
        chapters: serde_json::json!([]),
        external_urls: serde_json::json!([]),
        remote_trailers: serde_json::json!([]),
        extra_data,
        tmdb_collection_id: None,
        tmdb_collection_name: None,
        intro_start_ticks: None,
        intro_end_ticks: None,
        credits_start_ticks: None,
    }
}
