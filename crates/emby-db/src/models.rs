//! Database row models — map directly to PostgreSQL table columns.
//! These are distinct from DTOs: they reflect the DB schema, not the API contract.

use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::FromRow;
use uuid::Uuid;

// ============================================================
// Media item projection
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct MediaItemRow {
    /// Externally addressable playable/version record.
    pub id: i64,
    /// Canonical work that owns this version's shared metadata.
    pub entity_id: i64,
    /// Scanner-local presentation group. Distinct directories may retain
    /// separate presentation records while one canonical `entity_id` remains
    /// the single client-visible movie with selectable versions.
    pub presentation_id: i64,
    pub guid: Option<String>,
    pub etag: Option<String>,
    pub name: String,
    pub original_title: Option<String>,
    pub sort_name: Option<String>,
    pub r#type: String,
    pub parent_id: Option<i64>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub index_number: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub production_year: Option<i32>,
    pub community_rating: Option<f32>,
    pub official_rating: Option<String>,
    pub date_created: DateTime<Utc>,
    pub date_modified: Option<DateTime<Utc>>,
    pub premiere_date: Option<DateTime<Utc>>,
    pub end_date: Option<DateTime<Utc>>,
    pub run_time_ticks: Option<i64>,
    pub is_folder: bool,
    pub path: Option<String>,
    pub library_id: i64,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub average_frame_rate: Option<f32>,
    pub container: Option<String>,
    pub size: Option<i64>,
    /// The first source-level runtime is Emby's canonical display/runtime
    /// value when it is present; `run_time_ticks` remains the version fallback.
    pub media_source_run_time_ticks: Option<i64>,
    // JSONB columns
    pub media_sources: JsonValue,
    pub media_streams: JsonValue,
    pub provider_ids: JsonValue,
    pub image_tags: JsonValue,
    pub backdrop_image_tags: JsonValue,
    pub people: JsonValue,
    pub genres: JsonValue,
    pub studios: JsonValue,
    pub tags: JsonValue,
    pub chapters: JsonValue,
    pub external_urls: JsonValue,
    pub remote_trailers: JsonValue,
    pub locked_fields: JsonValue,
    pub extra_data: JsonValue,
    // Typed promoted columns (migration 008)
    #[sqlx(default)]
    pub is_locked: bool,
    #[sqlx(default)]
    pub tmdb_collection_id: Option<String>,
    #[sqlx(default)]
    pub tmdb_collection_name: Option<String>,
    #[sqlx(default)]
    pub strm_target: Option<String>,
    #[sqlx(default)]
    pub intro_start_ticks: Option<i64>,
    #[sqlx(default)]
    pub intro_end_ticks: Option<i64>,
    #[sqlx(default)]
    pub credits_start_ticks: Option<i64>,
}

impl MediaItemRow {
    pub fn is_playable(&self) -> bool {
        !self.is_folder
            && matches!(
                self.r#type.as_str(),
                "Movie" | "Episode" | "Video" | "Trailer" | "Audio" | "MusicVideo"
            )
    }

    /// Returns the resolved STRM playback target (from `media_versions.strm_target`),
    /// trimmed and non-empty.
    pub fn strm_target(&self) -> Option<&str> {
        self.strm_target
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// Returns the effective media playback / probe path: `strm_target()` for
    /// STRM items, otherwise `path`.
    pub fn play_path(&self) -> Option<&str> {
        self.strm_target()
            .or_else(|| self.path.as_deref().filter(|v| !v.is_empty()))
    }

    /// Returns whether this item's metadata is locked (`media_entities.is_locked`).
    pub fn is_locked(&self) -> bool {
        self.is_locked
    }

    /// Captures a compact snapshot before deleting this item so `library.deleted`
    /// webhook payloads retain Emby/MoviePilot identifiers after DB removal.
    pub fn to_deleted_webhook_summary(&self) -> emby_core::webhook::DeletedItemSummary {
        let series_name = self
            .extra_data
            .get("SeriesName")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        emby_core::webhook::DeletedItemSummary {
            id: self.id,
            name: self.name.clone(),
            item_type: self.r#type.clone(),
            path: self.path.clone(),
            series_id: self.series_id,
            season_id: self.season_id,
            series_name,
            parent_index_number: self.parent_index_number,
            index_number: self.index_number,
            production_year: self.production_year,
            run_time_ticks: self.media_source_run_time_ticks.or(self.run_time_ticks),
            provider_ids: self.provider_ids.clone(),
        }
    }
}

// ============================================================
// users
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: Uuid,
    pub name: String,
    pub password_hash: String,
    pub policy: JsonValue,
    pub configuration: JsonValue,
    pub is_disabled: bool,
    pub created_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
    pub last_activity_at: Option<DateTime<Utc>>,
}

// ============================================================
// user_item_data
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct UserItemDataRow {
    pub user_id: Uuid,
    pub data_key: String,
    pub playback_position_ticks: i64,
    pub play_count: i32,
    pub is_favorite: bool,
    pub played: bool,
    pub last_played_date: Option<DateTime<Utc>>,
    pub rating: Option<f32>,
    /// Internal Emby state. This deliberately is not serialized in
    /// `UserItemDataDto`; it only controls membership in the Resume query.
    pub hide_from_resume: bool,
}

// ============================================================
// libraries
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct LibraryRow {
    pub id: i64,
    pub name: String,
    pub r#type: String,
    pub paths: JsonValue,
    pub options: JsonValue,
    pub created_at: DateTime<Utc>,
    pub last_scan_at: Option<DateTime<Utc>>,
}

impl LibraryRow {
    pub fn is_virtual(&self) -> bool {
        self.options
            .get(emby_core::virtual_library::VIRTUAL_LIBRARY_OPTION_KEY)
            .is_some_and(serde_json::Value::is_object)
    }

    pub fn virtual_library_config(
        &self,
    ) -> Option<emby_core::virtual_library::VirtualLibraryConfig> {
        emby_core::virtual_library::VirtualLibraryConfig::parse_from_library_options(&self.options)
    }
}

// ============================================================
// sessions
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct SessionRow {
    pub id: String,
    pub user_id: Option<Uuid>,
    pub device_id: String,
    pub device_name: Option<String>,
    pub client_name: Option<String>,
    pub client_version: Option<String>,
    pub app_version: Option<String>,
    pub remote_end_point: Option<String>,
    pub last_activity_date: DateTime<Utc>,
    pub now_playing_item_id: Option<i64>,
    pub now_playing_position_ticks: Option<i64>,
    pub is_active: bool,
    pub capabilities: JsonValue,
    pub created_at: DateTime<Utc>,
}

// ============================================================
// devices
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct DeviceRow {
    pub internal_id: i64,
    pub id: String,
    pub name: Option<String>,
    pub custom_name: Option<String>,
    pub app_name: Option<String>,
    pub app_version: Option<String>,
    pub last_user_id: Option<Uuid>,
    pub last_user_name: Option<String>,
    pub date_last_activity: Option<DateTime<Utc>>,
    pub is_disabled: bool,
    pub options: JsonValue,
}

// ============================================================
// playlists
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct PlaylistRow {
    pub id: i64,
    pub name: String,
    pub user_id: Uuid,
    pub media_type: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct PlaylistItemRow {
    pub playlist_id: i64,
    pub entry_id: i64,
    pub data_key: String,
    #[sqlx(default)]
    pub item_id: Option<i64>,
    pub sort_order: i32,
}

// ============================================================
// collections
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct CollectionRow {
    pub id: i64,
    pub name: String,
    pub user_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub overview: Option<String>,
    pub provider_ids: JsonValue,
    pub is_locked: bool,
    pub date_modified: DateTime<Utc>,
    #[sqlx(default)]
    pub pinyin_sort_name: String,
}

// ============================================================
// images / user_images
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct ImageRow {
    pub id: i64,
    #[sqlx(rename = "owner_id")]
    pub item_id: i64,
    #[sqlx(default)]
    pub owner_type: Option<String>,
    pub image_type: String,
    pub image_index: i32,
    pub path: String,
    pub tag: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub size: Option<i64>,
    pub format: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct UserImageRow {
    pub id: i64,
    pub user_id: Uuid,
    pub image_type: String,
    pub image_index: i32,
    pub path: String,
    pub tag: String,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub size: Option<i64>,
    pub format: Option<String>,
}

// ============================================================
// activity_log
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct ActivityLogRow {
    pub id: i64,
    pub name: String,
    pub r#type: String,
    pub user_id: Option<Uuid>,
    pub activity_user_id: Option<i64>,
    pub item_id: Option<i64>,
    pub date: DateTime<Utc>,
    pub severity: String,
    pub short_overview: Option<String>,
    pub overview: Option<String>,
}

// ============================================================
// api_keys
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct ApiKeyRow {
    pub id: i64,
    pub key: String,
    pub name: String,
    pub user_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub app_version: String,
    pub reported_device_id: Option<String>,
    pub device_id: Option<i64>,
    pub device_name: Option<String>,
    pub ip_address: String,
}

// ============================================================
// user_notifications
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct UserNotificationRow {
    pub id: Uuid,
    pub notifier_key: String,
    pub friendly_name: String,
    pub enabled: bool,
    pub user_id: Option<Uuid>,
    pub user_ids: Vec<Uuid>,
    pub device_ids: Vec<String>,
    pub library_ids: Vec<i64>,
    pub event_ids: Vec<String>,
    pub is_self_notification: bool,
    pub group_items: bool,
    pub options: JsonValue,
    pub custom_headers: JsonValue,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ============================================================
// user_scrobble_accounts (Trakt & DuckLog)
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct UserScrobbleAccountRow {
    pub user_id: Uuid,
    pub provider: String,
    pub enabled: bool,
    pub remote_username: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub token_expires_at: DateTime<Utc>,
    pub scrobble_enabled: bool,
    pub sync_manual_playstate: bool,
    pub sync_favorites: bool,
    pub sync_collection: bool,
    pub import_watched_enabled: bool,
    pub import_playback_progress: bool,
    pub skip_unwatched_import: bool,
    pub excluded_library_ids: Vec<i64>,
    pub binding_version: i64,
    pub last_activities: JsonValue,
    pub last_etags: JsonValue,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct EntityScrapeState {
    pub status: Option<String>,
    pub error: Option<String>,
    pub attempted_at: Option<DateTime<Utc>>,
    pub next_retry_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, serde::Serialize, FromRow)]
pub struct ScrapeQueueItem {
    pub item_id: i64,
    pub library_id: i64,
    pub item_type: String,
    pub name: String,
    pub production_year: Option<i32>,
    pub media_path: Option<String>,
    pub nfo_path: Option<String>,
    #[sqlx(json)]
    pub image_paths: Vec<String>,
    pub force_title_search: bool,
    pub is_new: bool,
    // Only the repository advances retry state. Rescans cannot reset it.
    #[serde(skip)]
    pub attempts: i32,
    #[serde(skip)]
    pub next_retry_at: DateTime<Utc>,
    #[serde(skip)]
    pub last_error: Option<String>,
}

// ============================================================
// external_lists / external_list_items
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct ExternalListRow {
    pub id: i64,
    pub name: String,
    pub provider: String,
    pub source_url: String,
    pub source_list_id: String,
    pub output_mode: String,
    pub target_library_id: Option<i64>,
    pub target_collection_id: Option<i64>,
    pub show_missing_items: bool,
    pub collection_type: String,
    pub source_library_ids: Vec<i64>,
    pub pinned_item_ids: Vec<i64>,
    pub max_items: Option<i32>,
    pub auto_refresh_hours: i32,
    pub enabled: bool,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_sync_status: String,
    pub last_error: Option<String>,
    pub total_entries: i32,
    pub matched_entries: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ExternalListRow {
    /// Until the first successful sync, an adopted collection still owns
    /// its original membership. Later sync failures retain the last snapshot.
    pub fn uses_dynamic_projection(&self) -> bool {
        self.show_missing_items && self.last_synced_at.is_some()
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct ExternalListItemRow {
    pub id: i64,
    pub list_id: i64,
    pub position: i32,
    pub media_type: String,
    pub title: String,
    pub original_title: Option<String>,
    pub production_year: Option<i32>,
    pub overview: Option<String>,
    pub community_rating: Option<f32>,
    pub tmdb_id: Option<String>,
    pub imdb_id: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub genres: JsonValue,
    pub updated_at: DateTime<Utc>,
}

// ============================================================
// smart_collections
// ============================================================

#[derive(Debug, Clone, FromRow)]
pub struct SmartCollectionRow {
    pub collection_id: i64,
    pub name: String,
    pub overview: Option<String>,
    pub collection_type: String,
    pub config: JsonValue,
    pub matched_count: i32,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
