//! MediaItemRow -> BaseItemDto conversion, media source/stream normalization, and detail payload cache.

use emby_core::error::{AppError, AppResult};
use emby_dto::{
    base_item::BaseItemDto,
    enums::{ExtendedVideoTypes, LocationType, MediaProtocol, MediaSourceType, MediaStreamType},
    media_source::{MediaSourceInfo, MediaStream},
};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

use super::hierarchy::attach_tv_folder_metadata;
use super::people::{name_long_id_pairs_from_json, normalize_people_for_item};
use super::projection::{
    ItemProjection, is_video_like, project_item_dto_with_image_options, projection_keys,
};
use super::user_data::{default_user_data_json, user_data_json};
use crate::media_io::media_mime_type;
use crate::routes::library::emby_date;
use crate::state::ApiState;

pub(super) fn decode_jsonb_or_default<T>(item_id: Uuid, field: &str, value: Value) -> T
where
    T: serde::de::DeserializeOwned + Default,
{
    if value.is_null() {
        return T::default();
    }
    serde_json::from_value(value).unwrap_or_else(|error| {
        tracing::warn!(%item_id, field, %error, "Corrupt JSONB column; falling back to default");
        T::default()
    })
}

pub fn row_to_dto(row: emby_db::models::MediaItemRow) -> BaseItemDto {
    row_to_dto_with_server_id(row, None)
}

pub fn row_to_dto_with_server_id(
    row: emby_db::models::MediaItemRow,
    server_id: Option<&str>,
) -> BaseItemDto {
    let row_id = row.id;
    let id = row.public_id.to_string();
    let item_type = row.r#type.clone();
    let presentation_unique_key =
        movie_entity_unique_key(&id, row.entity_id, &item_type, server_id);
    let parent_id = row.parent_public_id.or_else(|| {
        (is_video_like(&item_type) || item_type == "Series")
            .then_some(row.library_public_id)
            .flatten()
    });
    let is_strm_item = is_strm_item_row(&row);
    let stored_streams: Vec<MediaStream> =
        decode_jsonb_or_default(row_id, "media_streams", row.media_streams.clone());
    let stored_sources: Vec<MediaSourceInfo> =
        decode_jsonb_or_default(row_id, "media_sources", row.media_sources.clone());
    let strm_has_target_info =
        is_strm_item && strm_item_has_target_media_info(&row, &stored_sources, &stored_streams);
    let media_streams = if is_strm_item && !strm_has_target_info {
        Vec::new()
    } else {
        normalize_media_streams(stored_streams)
    };
    let media_sources = normalize_media_sources(stored_sources, &row, &media_streams, None, None);
    let real_frame_rate = media_streams
        .iter()
        .find(|stream| stream.stream_type == Some(MediaStreamType::Video))
        .and_then(|stream| stream.real_frame_rate);
    let people = normalize_people_for_item(
        &item_type,
        decode_jsonb_or_default(row_id, "people", row.people.clone()),
    );
    let has_subtitles = media_streams
        .iter()
        .any(|s| s.stream_type == Some(MediaStreamType::Subtitle));
    let media_source_count = if media_sources.is_empty() {
        None
    } else {
        Some(media_sources.len() as i32)
    };
    let image_tags: std::collections::HashMap<String, String> =
        decode_jsonb_or_default(row_id, "image_tags", row.image_tags);
    let primary_image_tag = image_tags.get("Primary").cloned();
    let has_primary_image = primary_image_tag.is_some();
    let backdrop_image_tags: Vec<String> =
        decode_jsonb_or_default(row_id, "backdrop_image_tags", row.backdrop_image_tags);
    let series_name = row
        .extra_data
        .get("SeriesName")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let season_name = if item_type == "Season" {
        Some(row.name.clone())
    } else {
        row.extra_data
            .get("SeasonName")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let status = row
        .extra_data
        .get("Status")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let critic_rating = row.extra_data.get("CriticRating").and_then(|value| {
        value.as_f64().map(|number| number as f32).or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f32>().ok())
        })
    });
    let air_time = row
        .extra_data
        .get("AirTime")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let air_days: Vec<emby_dto::enums::DayOfWeek> = row
        .extra_data
        .get("AirDays")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let forced_sort_name = row
        .extra_data
        .get("ForcedSortName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| row.sort_name.clone());
    let lock_data = row.is_locked
        || row
            .extra_data
            .get("LockData")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let series_primary_image_tag = row
        .extra_data
        .get("SeriesPrimaryImageTag")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let series_primary_image_item_id = row
        .extra_data
        .get("SeriesPrimaryImageItemId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let parent_backdrop_item_id = row
        .extra_data
        .get("ParentBackdropItemId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let parent_logo_item_id = row
        .extra_data
        .get("ParentLogoItemId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let parent_logo_image_tag = row
        .extra_data
        .get("ParentLogoImageTag")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let parent_thumb_item_id = row
        .extra_data
        .get("ParentThumbItemId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let parent_thumb_image_tag = row
        .extra_data
        .get("ParentThumbImageTag")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let (parent_thumb_item_id, parent_thumb_image_tag) = canonical_parent_thumb(
        parent_thumb_item_id,
        parent_thumb_image_tag,
        series_primary_image_tag.as_deref(),
    );
    let parent_backdrop_image_tags: Vec<String> = row
        .extra_data
        .get("ParentBackdropImageTags")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let production_locations: Vec<String> = row
        .extra_data
        .get("ProductionLocations")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let file_name = row.path.as_deref().and_then(|p| {
        std::path::Path::new(p)
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
    });
    let bitrate = media_sources
        .iter()
        .filter_map(|s| s.bitrate)
        .max()
        .or_else(|| {
            let sum: i32 = media_streams.iter().filter_map(|s| s.bit_rate).sum();
            (sum > 0).then_some(sum)
        });
    let is_video_item = video_item_media_type(&item_type).is_some();
    let primary_image_aspect_ratio = if item_type == "Episode" {
        match (row.width, row.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some(width as f64 / height as f64)
            }
            _ if has_primary_image => Some(16.0 / 9.0),
            _ => None,
        }
    } else if has_primary_image {
        Some(2.0 / 3.0)
    } else {
        match (row.width, row.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some(width as f64 / height as f64)
            }
            _ => None,
        }
    };
    let normalized_container = normalize_container_name(row.container.as_deref());
    let mime_type = if is_video_item && (!is_strm_item || strm_has_target_info) {
        media_sources
            .first()
            .and_then(|source| source.mime_type.clone())
            .or_else(|| {
                media_mime_type(normalized_container.as_deref(), row.path.as_deref())
                    .map(str::to_string)
            })
    } else {
        None
    };
    let canonical_run_time_ticks = row
        .media_source_run_time_ticks
        .or_else(|| {
            media_sources
                .iter()
                .find_map(|source| source.run_time_ticks)
        })
        .or(row.run_time_ticks);
    let size = if is_strm_item && !strm_has_target_info {
        Some(0)
    } else {
        row.size
    };
    let run_time_ticks = if is_strm_item && !strm_has_target_info {
        None
    } else {
        canonical_run_time_ticks
    };
    let studios = name_long_id_pairs_from_json(&row.studios, "studio");
    let genre_items = name_long_id_pairs_from_json(&row.genres, "genre");
    let tag_items = name_long_id_pairs_from_json(&row.tags, "tag");
    let guid = row
        .guid
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    BaseItemDto {
        id: Some(id.clone()),
        guid,
        server_id: server_id.map(str::to_string),
        name: Some(row.name),
        original_title: row.original_title,
        video_codec: row.video_codec,
        audio_codec: row.audio_codec,
        average_frame_rate: row.average_frame_rate,
        real_frame_rate,
        sort_name: row.sort_name,
        forced_sort_name,
        item_type: Some(item_type.clone()),
        etag: Some(stable_tag(&format!("{id}:{:?}", row.date_modified))),
        parent_id: parent_id.map(|id| id.to_string()),
        series_id: row.series_public_id.map(|id| id.to_string()),
        season_id: row.season_public_id.map(|id| id.to_string()),
        series_name,
        season_name,
        index_number: row.index_number,
        parent_index_number: row.parent_index_number,
        production_year: row.production_year,
        community_rating: row.community_rating,
        critic_rating,
        official_rating: row.official_rating,
        production_locations,
        overview: row.overview,
        run_time_ticks,
        is_folder: Some(row.is_folder),
        path: row.path,
        container: normalized_container,
        mime_type,
        size,
        bitrate,
        file_name,
        width: row.width,
        height: row.height,
        provider_ids: serde_json::from_value(row.provider_ids).ok(),
        primary_image_tag: primary_image_tag.clone(),
        primary_image_item_id: if has_primary_image {
            Some(id.clone())
        } else {
            None
        },
        image_tags,
        backdrop_image_tags,
        primary_image_aspect_ratio,
        date_modified: row.date_modified.map(emby_date),
        parent_primary_image_item_id: if has_primary_image {
            Some(id.clone())
        } else {
            series_primary_image_item_id.clone()
        },
        parent_primary_image_tag: primary_image_tag.or_else(|| series_primary_image_tag.clone()),
        parent_logo_item_id: parent_logo_image_tag
            .as_ref()
            .and_then(|_| parent_logo_item_id.or_else(|| series_primary_image_item_id.clone())),
        parent_logo_image_tag,
        parent_backdrop_item_id,
        parent_backdrop_image_tags,
        parent_thumb_item_id,
        parent_thumb_image_tag,
        genres: decode_jsonb_or_default(row_id, "genres", row.genres),
        genre_items,
        studios,
        tags: decode_jsonb_or_default(row_id, "tags", row.tags),
        tag_items,
        taglines: row
            .tagline
            .into_iter()
            .filter(|value| !value.trim().is_empty())
            .collect(),
        external_urls: decode_jsonb_or_default(row_id, "external_urls", row.external_urls),
        remote_trailers: decode_jsonb_or_default(row_id, "remote_trailers", row.remote_trailers),
        locked_fields: decode_jsonb_or_default(row_id, "locked_fields", row.locked_fields),
        people,
        chapters: normalized_chapters_for_item(row_id, &row.chapters),
        media_streams,
        media_sources,
        date_created: Some(emby_date(row.date_created)),
        premiere_date: row.premiere_date.map(emby_date),
        end_date: row.end_date.map(emby_date),
        status,
        air_time,
        air_days,
        can_delete: Some(matches!(
            item_type.as_str(),
            "Movie" | "Episode" | "Video" | "Trailer" | "Series" | "Season"
        )),
        can_download: Some(matches!(
            item_type.as_str(),
            "Movie" | "Episode" | "Video" | "Trailer"
        )),
        local_trailer_count: Some(0),
        part_count: if is_video_item { Some(1) } else { None },
        lock_data: Some(lock_data),
        enable_media_source_display: Some(true),
        has_subtitles: Some(has_subtitles),
        is_hd: is_emby_hd_width(row.width),
        display_preferences_id: Some(id.clone()),
        presentation_unique_key: Some(presentation_unique_key),
        display_order: (item_type == "Series").then(|| "Aired".into()),
        supports_sync: Some(true),
        media_source_count,
        media_type: video_item_media_type(&item_type).map(String::from),
        series_primary_image_tag,
        location_type: Some(LocationType::FileSystem),
        play_access: Some("Full".into()),
        video_type: video_item_media_type(&item_type).map(|_| "VideoFile".into()),
        ..Default::default()
    }
}

/// Builds a playable-item detail DTO from every physical version in its
/// client-visible group. The requested physical item remains the DTO's `Id`,
/// while every selectable source retains the version ID that owns it.
pub(super) fn playable_item_dto_with_server_id(
    representative: emby_db::models::MediaItemRow,
    mut versions: Vec<emby_db::models::MediaItemRow>,
    server_id: Option<&str>,
) -> Option<BaseItemDto> {
    versions.sort_by_key(|row| row.public_id);
    if versions.is_empty() {
        return None;
    }
    let mut dto = row_to_dto_with_server_id(representative, server_id);
    let media_sources = media_sources_for_version_rows(&versions);
    let has_subtitles = media_sources.iter().any(|source| {
        source
            .media_streams
            .iter()
            .any(|stream| stream.stream_type == Some(MediaStreamType::Subtitle))
    });
    dto.media_source_count = (!media_sources.is_empty()).then_some(media_sources.len() as i32);
    dto.has_subtitles = Some(has_subtitles);
    dto.media_sources = media_sources;
    Some(dto)
}

/// Normalize all physical media sources while preserving their version-level
/// `ItemId` values. PlaybackInfo uses the same helper to expose an identical
/// version list after a client opens the representative playable item.
pub(crate) fn media_sources_for_version_rows(
    rows: &[emby_db::models::MediaItemRow],
) -> Vec<MediaSourceInfo> {
    rows.iter()
        .cloned()
        .flat_map(|row| row_to_dto(row).media_sources)
        .collect()
}

/// Browse and search list DTOs intentionally expose only their representative
/// version. Emby sends the complete version set from detail and PlaybackInfo,
/// not from an Items collection response.
pub(crate) fn rows_to_list_dtos_with_server_id(
    rows: Vec<emby_db::models::MediaItemRow>,
    server_id: Option<&str>,
    projection: ItemProjection,
    fields: Option<&str>,
) -> Vec<BaseItemDto> {
    let mut allowed_cache: HashMap<String, HashSet<&'static str>> = HashMap::new();
    rows.into_iter()
        .map(|row| {
            let allowed = allowed_cache
                .entry(row.r#type.clone())
                .or_insert_with(|| projection_keys(projection, fields, &row.r#type, true));
            row_to_list_dto_with_allowed(row, server_id, allowed)
        })
        .collect()
}

/// Materializing a large page deserializes several JSON columns for every item.
/// Run typical browse pages (<= 100 items) inline to avoid thread-handoff
/// latency, and offload wider pages to blocking threads capped by a semaphore
/// so wide bursts cannot starve playback heartbeats.
pub(super) async fn rows_to_list_dtos_off_thread(
    state: &ApiState,
    rows: Vec<emby_db::models::MediaItemRow>,
    server_id: Option<&str>,
    projection: ItemProjection,
    fields: Option<&str>,
) -> AppResult<Vec<BaseItemDto>> {
    if rows.len() <= 100 {
        return Ok(rows_to_list_dtos_with_server_id(
            rows, server_id, projection, fields,
        ));
    }
    let _permit = state.acquire_item_dto_permit().await?;
    let server_id = server_id.map(str::to_owned);
    let fields = fields.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        rows_to_list_dtos_with_server_id(rows, server_id.as_deref(), projection, fields.as_deref())
    })
    .await
    .map_err(|error| AppError::InternalError(format!("Item DTO task failed: {error}")))
}

/// List routes project a small subset of a media item's data after building a
/// DTO.  Do not deserialize the large JSON columns (streams, chapters, cast,
/// and taxonomy data) when that projection cannot return them.  Detail and
/// playback routes deliberately use [`row_to_dto_with_server_id`] directly so
/// they retain the complete media description.
fn row_to_list_dto_with_allowed(
    mut row: emby_db::models::MediaItemRow,
    server_id: Option<&str>,
    allowed: &HashSet<&'static str>,
) -> BaseItemDto {
    let empty_array = || Value::Array(Vec::new());
    let empty_object = || Value::Object(Map::new());

    if !allowed.contains("People") && row.r#type != "Series" {
        row.people = empty_array();
    }
    if !allowed.contains("Chapters") {
        row.chapters = empty_array();
    }
    if !allowed.contains("ProviderIds") {
        row.provider_ids = empty_object();
    }
    if !allowed.contains("Genres") && !allowed.contains("GenreItems") {
        row.genres = empty_array();
    }
    if !allowed.contains("Studios") {
        row.studios = empty_array();
    }
    if !allowed.contains("Tags") && !allowed.contains("TagItems") {
        row.tags = empty_array();
    }
    if !allowed.contains("ExternalUrls") {
        row.external_urls = empty_array();
    }
    if !allowed.contains("RemoteTrailers") {
        row.remote_trailers = empty_array();
    }
    if !allowed.contains("LockedFields") {
        row.locked_fields = empty_array();
    }

    // Sources also supply canonical runtime, size, bitrate, and container
    // values.  Retain them whenever any such field can reach the response.
    let needs_media_description = [
        "MediaSources",
        "MediaStreams",
        "RunTimeTicks",
        "Size",
        "Bitrate",
        "Container",
    ]
    .iter()
    .any(|key| allowed.contains(key));
    if !needs_media_description {
        row.media_sources = empty_array();
        row.media_streams = empty_array();
    }

    row_to_dto_with_server_id(row, server_id)
}

pub(super) async fn dto_with_playable_versions(
    state: &ApiState,
    row: emby_db::models::MediaItemRow,
    server_id: Option<&str>,
) -> AppResult<BaseItemDto> {
    let versions = match row.r#type.as_str() {
        "Movie" => emby_db::repo::items::get_by_entity_ids(&state.db, &[row.entity_id]).await?,
        "Episode" => emby_db::repo::items::get_by_entity_ids(&state.db, &[row.entity_id]).await?,
        _ => return Ok(row_to_dto_with_server_id(row, server_id)),
    };
    // Do not make a detail view wait for cloud-drive I/O. Missing probe facts
    // are filled in the background; the next detail or PlaybackInfo request
    // observes the persisted result.
    crate::routes::media_info::queue_missing_playback_media_info(state, &versions).await;
    let representative = versions
        .iter()
        .find(|version| version.id == row.id)
        .cloned()
        .unwrap_or(row);
    Ok(
        playable_item_dto_with_server_id(representative.clone(), versions, server_id)
            .unwrap_or_else(|| row_to_dto_with_server_id(representative, server_id)),
    )
}

pub(super) const ITEM_DETAIL_SHARED_CACHE_TTL: Duration = Duration::from_secs(120);
pub(super) const ITEM_DETAIL_USER_CACHE_TTL: Duration = Duration::from_secs(30);

/// A detail page consists mostly of immutable catalogue metadata. Cache that
/// common payload by physical version, then add the user's play state below.
/// This keeps one hot title cheap for hundreds of users without ever sharing
/// favourites, resume position, or download policy between them.
pub(super) fn shared_item_detail_cache_key(item_id: Uuid) -> String {
    format!("item-detail:shared:{item_id}")
}

pub(super) fn user_item_detail_cache_key(item_id: Uuid) -> String {
    format!("item-detail:user:{item_id}")
}

pub(super) fn local_user_item_detail_cache_key(user_id: Uuid, item_id: Uuid) -> String {
    format!("item-detail:local:user:{user_id}:{item_id}")
}

pub(super) fn supports_shared_item_detail_cache(item_type: &str) -> bool {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer")
}

pub(super) async fn item_detail_payload(
    state: &ApiState,
    row: emby_db::models::MediaItemRow,
) -> AppResult<Value> {
    let cacheable = supports_shared_item_detail_cache(&row.r#type);
    let cache_key = shared_item_detail_cache_key(row.id);
    if cacheable {
        if let Some(value) = state.cached_item_detail_locally(&cache_key) {
            crate::routes::media_info::queue_missing_playback_media_info(
                state,
                std::slice::from_ref(&row),
            )
            .await;
            return Ok(value);
        }
        if let Some(value) = state.cached_media_read_json(&cache_key).await {
            state.cache_item_detail_locally(
                cache_key.clone(),
                value.clone(),
                ITEM_DETAIL_USER_CACHE_TTL,
            );
            // A cached metadata projection must not suppress a later retry of
            // an incomplete technical probe. The queue is single-flight, so
            // this is only bookkeeping while another probe is already active.
            crate::routes::media_info::queue_missing_playback_media_info(
                state,
                std::slice::from_ref(&row),
            )
            .await;
            return Ok(value);
        }
        let cache_lock = state.media_read_cache_lock(cache_key.clone());
        let _cache_lock_guard = cache_lock.lock().await;
        if let Some(value) = state.cached_item_detail_locally(&cache_key) {
            crate::routes::media_info::queue_missing_playback_media_info(
                state,
                std::slice::from_ref(&row),
            )
            .await;
            return Ok(value);
        }
        if let Some(value) = state.cached_media_read_json(&cache_key).await {
            state.cache_item_detail_locally(
                cache_key.clone(),
                value.clone(),
                ITEM_DETAIL_USER_CACHE_TTL,
            );
            crate::routes::media_info::queue_missing_playback_media_info(
                state,
                std::slice::from_ref(&row),
            )
            .await;
            return Ok(value);
        }
        let row_id = row.id;
        let value = build_item_detail_payload(state, row).await?;
        state.cache_item_detail_locally(
            cache_key.clone(),
            value.clone(),
            ITEM_DETAIL_SHARED_CACHE_TTL,
        );
        state
            .cache_item_detail_json(row_id, &cache_key, &value, ITEM_DETAIL_SHARED_CACHE_TTL)
            .await;
        return Ok(value);
    }
    build_item_detail_payload(state, row).await
}

pub(super) async fn build_item_detail_payload(
    state: &ApiState,
    row: emby_db::models::MediaItemRow,
) -> AppResult<Value> {
    let mut dto =
        dto_with_playable_versions(state, row, Some(state.config.server_id.as_str())).await?;
    attach_tv_folder_metadata(state, std::slice::from_mut(&mut dto)).await?;
    serde_json::to_value(project_item_dto_with_image_options(
        dto,
        ItemProjection::Detail,
        None,
        None,
        None,
        None,
    ))
    .map_err(|error| AppError::InternalError(format!("Cannot encode item detail: {error}")))
}

pub(super) async fn attach_user_data_to_detail_payload(
    state: &ApiState,
    payload: &mut Value,
    user_id: Uuid,
    item_id: Uuid,
    downloads_allowed: bool,
) -> AppResult<()> {
    let runtime_ticks = payload.get("RunTimeTicks").and_then(Value::as_i64);
    let user_data = emby_db::repo::playstate::get(&state.db, user_id, item_id)
        .await?
        .map(|data| user_data_json(&data, runtime_ticks))
        .unwrap_or_else(default_user_data_json);
    let object = payload
        .as_object_mut()
        .ok_or_else(|| AppError::InternalError("Cached item detail is not an object".into()))?;
    object.insert("UserData".into(), user_data);
    if !downloads_allowed {
        object.insert("CanDownload".into(), Value::Bool(false));
    }
    Ok(())
}

/// Movie versions identified as one canonical work share Emby's presentation
/// key even when their physical files live in different directories.
pub(super) fn movie_entity_unique_key(
    item_id: &str,
    entity_id: uuid::Uuid,
    item_type: &str,
    server_id: Option<&str>,
) -> String {
    if item_type != "Movie" {
        return item_id.to_string();
    }

    let server_id = server_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| id.replace('-', ""));

    match server_id {
        Some(server_id) => format!("p-linlang-Movie-{entity_id}-{server_id}"),
        None => format!("p-linlang-Movie-{entity_id}"),
    }
}

/// Emby uses the encoded video width for the `IsHD` projection and filter.
/// A portrait 1080x1920 file is therefore SD for this purpose, while a
/// 1280x544 file is HD.
pub(super) fn is_emby_hd_width(width: Option<i32>) -> Option<bool> {
    width.map(|value| value >= 1280)
}

pub(super) fn canonical_parent_thumb(
    item_id: Option<String>,
    image_tag: Option<String>,
    series_primary_image_tag: Option<&str>,
) -> (Option<String>, Option<String>) {
    if image_tag.as_deref() == series_primary_image_tag {
        (None, None)
    } else {
        (item_id, image_tag)
    }
}

pub fn normalize_media_streams(mut streams: Vec<MediaStream>) -> Vec<MediaStream> {
    for stream in &mut streams {
        let stream_type = stream
            .stream_type
            .clone()
            .unwrap_or(MediaStreamType::Unknown);
        stream.protocol.get_or_insert(MediaProtocol::File);

        if stream.display_language.is_none() {
            stream.display_language = stream.language.as_deref().map(display_language);
        }

        if stream.display_title.is_none() {
            stream.display_title = Some(match stream_type {
                MediaStreamType::Video => build_video_display_title(stream),
                MediaStreamType::Audio => build_audio_display_title(stream),
                MediaStreamType::Subtitle => build_subtitle_display_title(stream),
                _ => stream
                    .codec
                    .clone()
                    .or_else(|| stream.title.clone())
                    .unwrap_or_else(|| "Unknown".into()),
            });
        }

        if stream_type == MediaStreamType::Subtitle {
            let codec = stream.codec.as_deref().unwrap_or_default().to_lowercase();
            stream.is_text_subtitle_stream |= matches!(
                codec.as_str(),
                "srt" | "subrip" | "ass" | "ssa" | "vtt" | "webvtt" | "ttml"
            );
            stream.supports_external_stream |= stream.is_external;
        }
    }
    streams
}

pub fn normalize_media_sources(
    mut sources: Vec<MediaSourceInfo>,
    row: &emby_db::models::MediaItemRow,
    streams: &[MediaStream],
    direct_stream_url: Option<String>,
    transcoding_url: Option<String>,
) -> Vec<MediaSourceInfo> {
    if sources.is_empty() && video_item_media_type(&row.r#type).is_some() {
        sources.push(MediaSourceInfo::default());
    }
    let chapters = normalized_chapters_for_item(row.id, &row.chapters);

    let is_strm_item = is_strm_item_row(row);
    let strm_has_target_info =
        is_strm_item && strm_item_has_target_media_info(row, &sources, streams);
    let default_path = row.play_path().map(String::from);

    for (source_index, source) in sources.iter_mut().enumerate() {
        let path = source.path.clone().or_else(|| default_path.clone());
        let (protocol, is_remote) = path
            .as_deref()
            .map(media_protocol_for_path)
            .unwrap_or((MediaProtocol::File, false));
        let media_streams = if source.media_streams.is_empty() {
            streams.to_vec()
        } else {
            normalize_media_streams(std::mem::take(&mut source.media_streams))
        };

        // Emby derives the primary source ID from the externally visible
        // decimal item ID. Existing rows may still hold the pre-migration
        // UUID-based value, so replace that legacy form too. Preserve an
        // explicitly stored alternate-source ID after the primary source.
        let canonical_source_id = format!("mediasource_{}", row.public_id);
        let legacy_source_id = format!("mediasource_{}", row.id);
        let legacy_raw_source_id = row.id.to_string();
        if source_index == 0
            || source.id.is_none()
            || source.id.as_deref() == Some(legacy_raw_source_id.as_str())
            || source.id.as_deref() == Some(legacy_source_id.as_str())
        {
            source.id = Some(canonical_source_id);
        }
        source.item_id = Some(row.public_id.to_string());
        source.path = path;
        source.protocol = Some(protocol);
        source.source_type.get_or_insert(MediaSourceType::Default);
        if is_strm_item && !strm_has_target_info {
            source.container = Some("strm".into());
            source.mime_type = None;
            source.size = Some(0);
            source.run_time_ticks = None;
            source.bitrate = None;
            source.video_type = None;
            source.default_audio_stream_index = None;
            source.default_subtitle_stream_index = None;
        } else {
            source.container = source
                .container
                .as_deref()
                .and_then(|container| normalize_container_name(Some(container)))
                .or_else(|| normalize_container_name(row.container.as_deref()));
            if source
                .mime_type
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                source.mime_type =
                    media_mime_type(source.container.as_deref(), source.path.as_deref())
                        .map(str::to_string);
            }
            source.size = source.size.or(row.size);
        }
        if is_strm_item {
            // A STRM source name is a presentation value derived from its
            // target. Regenerate it on every response so legacy rows that
            // stored a URL-escaped name cannot leak that encoding to clients.
            source.name = source.path.as_deref().and_then(display_media_source_name);
        } else if source
            .name
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            source.name = media_source_name(row, source.path.as_deref());
        }
        source.is_remote = is_remote;
        if !is_strm_item || strm_has_target_info {
            source.run_time_ticks = source.run_time_ticks.or(row.run_time_ticks);
        }
        source.supports_transcoding = true;
        source.supports_direct_stream = true;
        source.supports_direct_play = true;
        source.supports_probing = true;
        if !is_strm_item {
            source.video_type.get_or_insert_with(|| "VideoFile".into());
        } else {
            source.video_type = None;
        }
        source.media_streams = if is_strm_item && !strm_has_target_info {
            Vec::new()
        } else {
            media_streams
        };
        if source.chapters.is_empty() {
            source.chapters = chapters.clone();
        }
        source.add_api_key_to_direct_stream_url.get_or_insert(false);
        source.has_mixed_protocols.get_or_insert(false);
        if !is_strm_item || strm_has_target_info {
            source.bitrate = source
                .bitrate
                .or_else(|| source.media_streams.iter().filter_map(|s| s.bit_rate).max());
            source.default_audio_stream_index = source.default_audio_stream_index.or_else(|| {
                source
                    .media_streams
                    .iter()
                    .find(|s| s.stream_type == Some(MediaStreamType::Audio) && s.is_default)
                    .or_else(|| {
                        source
                            .media_streams
                            .iter()
                            .find(|s| s.stream_type == Some(MediaStreamType::Audio))
                    })
                    .map(|s| s.index)
            });
            if !is_strm_item {
                source.default_subtitle_stream_index =
                    source.default_subtitle_stream_index.or_else(|| {
                        source
                            .media_streams
                            .iter()
                            .find(|s| {
                                s.stream_type == Some(MediaStreamType::Subtitle) && s.is_default
                            })
                            .map(|s| s.index)
                    });
            } else {
                source.default_subtitle_stream_index = None;
            }
        } else if is_strm_item {
            source.default_subtitle_stream_index = None;
        }
        source.direct_stream_url = source
            .direct_stream_url
            .clone()
            .or_else(|| direct_stream_url.clone());
        source.transcoding_url = source
            .transcoding_url
            .clone()
            .or_else(|| transcoding_url.clone());
    }

    sources
}

pub(super) fn normalized_chapters_for_item(
    item_id: Uuid,
    value: &Value,
) -> Vec<emby_dto::media_source::ChapterInfo> {
    let mut chapters: Vec<emby_dto::media_source::ChapterInfo> =
        decode_jsonb_or_default(item_id, "chapters", value.clone());
    for (index, chapter) in chapters.iter_mut().enumerate() {
        chapter.chapter_index.get_or_insert(index as i32);
    }
    chapters
}

pub(super) fn media_protocol_for_path(path: &str) -> (MediaProtocol, bool) {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        (MediaProtocol::Http, true)
    } else if lower.starts_with("rtmp://") {
        (MediaProtocol::Rtmp, true)
    } else if lower.starts_with("rtsp://") {
        (MediaProtocol::Rtsp, true)
    } else if lower.starts_with("ftp://") {
        (MediaProtocol::Ftp, true)
    } else if lower.starts_with("mms://") {
        (MediaProtocol::Mms, true)
    } else {
        (MediaProtocol::File, false)
    }
}

pub(super) fn video_item_media_type(item_type: &str) -> Option<&'static str> {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer").then_some("Video")
}

pub(super) fn is_strm_item_row(row: &emby_db::models::MediaItemRow) -> bool {
    row.path.as_deref().is_some_and(|path| {
        std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
    }) || row.strm_target().is_some()
}

pub(super) fn strm_item_has_target_media_info(
    row: &emby_db::models::MediaItemRow,
    sources: &[MediaSourceInfo],
    streams: &[MediaStream],
) -> bool {
    fn has_non_strm_container(value: Option<&str>) -> bool {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some_and(|value| !value.eq_ignore_ascii_case("strm"))
    }

    row.size.is_some_and(|size| size > 0)
        || row.run_time_ticks.is_some_and(|ticks| ticks > 0)
        || has_non_strm_container(row.container.as_deref())
        || !streams.is_empty()
        || sources.iter().any(|source| {
            source.size.is_some_and(|size| size > 0)
                || source.run_time_ticks.is_some_and(|ticks| ticks > 0)
                || has_non_strm_container(source.container.as_deref())
                || !source.media_streams.is_empty()
        })
}

pub(super) fn normalize_container_name(container: Option<&str>) -> Option<String> {
    container.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        match s.to_ascii_lowercase().as_str() {
            "matroska" => "mkv".to_string(),
            "quicktime" | "mov,mp4,m4a,3gp,3g2,mj2" => "mp4".to_string(),
            other => other.to_string(),
        }
    })
}

pub(crate) fn display_media_source_name(path: &str) -> Option<String> {
    let path_without_query = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_end_matches('/');
    let file_component = path_without_query.rsplit('/').next()?;

    // Remote STRM targets can carry an entire original path in their final URL
    // component (for example cd2's `%2F115%2F...%2Fmovie.mkv`). Decode only the
    // display component; the stored target and playback URL must remain verbatim.
    let decoded_component = if path_without_query.contains("://") {
        urlencoding::decode(file_component)
            .map(|value| value.into_owned())
            .unwrap_or_else(|_| file_component.to_string())
    } else {
        file_component.to_string()
    };

    std::path::Path::new(&decoded_component)
        .file_stem()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

pub(super) fn media_source_name(
    row: &emby_db::models::MediaItemRow,
    path: Option<&str>,
) -> Option<String> {
    path.and_then(display_media_source_name)
        .or_else(|| row.path.as_deref().and_then(display_media_source_name))
        .or_else(|| Some(row.name.clone()))
}

pub(super) fn build_video_display_title(stream: &MediaStream) -> String {
    let mut parts = Vec::new();
    if let Some(height) = stream.height {
        parts.push(if height >= 2160 {
            "4K".into()
        } else if height >= 1080 {
            "1080p".into()
        } else if height >= 720 {
            "720p".into()
        } else {
            format!("{height}p")
        });
    }
    if matches!(stream.extended_video_type, Some(ExtendedVideoTypes::Hdr10)) {
        parts.push("HDR 10".into());
    } else if stream
        .video_range
        .as_deref()
        .map(|v| v.to_lowercase().contains("hdr"))
        .unwrap_or(false)
    {
        parts.push(stream.video_range.clone().unwrap_or_default());
    }
    if let Some(codec) = stream.codec.as_deref() {
        parts.push(codec.to_uppercase());
    }
    if parts.is_empty() {
        "Video".into()
    } else {
        parts.join(" ")
    }
}

pub(super) fn build_audio_display_title(stream: &MediaStream) -> String {
    let mut title = Vec::new();
    if let Some(lang) = stream.language.as_deref() {
        title.push(display_language(lang));
    }
    // AAC-LC is the normal AAC profile.  Emby presents it as "AAC", not the
    // implementation detail "LC"; exposing only the latter makes clients
    // show a misleading "LC stereo" label.
    let profile_is_baseline_aac = stream
        .codec
        .as_deref()
        .is_some_and(|codec| codec.eq_ignore_ascii_case("aac"))
        && stream
            .profile
            .as_deref()
            .is_some_and(|profile| profile.eq_ignore_ascii_case("lc"));
    if let Some(profile) = stream
        .profile
        .as_deref()
        .filter(|value| !value.is_empty() && !profile_is_baseline_aac)
    {
        title.push(profile.to_string());
    } else if let Some(codec) = stream.codec.as_deref() {
        title.push(codec.to_uppercase());
    }
    if let Some(layout) = stream.channel_layout.as_deref() {
        title.push(layout.to_string());
    } else if let Some(channels) = stream.channels {
        title.push(match channels {
            1 => "mono".into(),
            2 => "stereo".into(),
            n => format!("{n} ch"),
        });
    }
    if stream.is_default {
        title.push("(默认)".into());
    }
    if title.is_empty() {
        "Audio".into()
    } else {
        title.join(" ")
    }
}

pub(super) fn build_subtitle_display_title(stream: &MediaStream) -> String {
    let mut title = Vec::new();
    if let Some(lang) = stream.language.as_deref() {
        title.push(display_subtitle_language(lang, stream.title.as_deref()));
    }
    if let Some(codec) = stream.codec.as_deref() {
        let codec = codec.to_uppercase();
        if stream.is_default {
            title.push(format!("(默认 {codec})"));
        } else {
            title.push(format!("({codec})"));
        }
    } else if stream.is_default {
        title.push("(默认)".into());
    }
    if stream.is_forced {
        title.push("(强制)".into());
    }
    if title.is_empty() {
        "Subtitle".into()
    } else {
        title.join(" ")
    }
}

pub(super) fn display_subtitle_language(code: &str, title: Option<&str>) -> String {
    if let Some(title) = title {
        if title.contains("简体") || title.contains("简體") {
            return "Chinese Simplified".into();
        }
        if title.contains("繁体") || title.contains("繁體") {
            return "Chinese Traditional".into();
        }
    }
    display_language(code)
}

pub(super) fn display_language(code: &str) -> String {
    match code.to_lowercase().as_str() {
        "chi" | "zho" | "zh" | "chs" | "cht" | "cn" | "zh-cn" | "zh-hans" => "Chinese",
        "eng" | "en" | "en-us" | "en-gb" => "English",
        "jpn" | "ja" | "jp" => "Japanese",
        "kor" | "ko" | "kr" => "Korean",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "spa" | "es" => "Spanish",
        "ita" | "it" => "Italian",
        "und" | "" => "Undetermined",
        other => other,
    }
    .to_string()
}

pub(super) fn stable_tag(value: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    format!("{:016x}", h.finish())
}
