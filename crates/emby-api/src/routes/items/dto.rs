//! Media item projections, version selection, and detail payload caching.

use emby_core::error::{AppError, AppResult};
use emby_dto::{base_item::BaseItemDto, enums::MediaStreamType, media_source::MediaSourceInfo};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

use super::hierarchy::attach_tv_folder_metadata;
use super::projection::{ItemProjection, project_item_dto_with_image_options, projection_keys};
use super::user_data::{default_user_data_json, user_data_json};
pub(super) use crate::routes::library::stable_tag;
use crate::state::ApiState;
pub(crate) use emby_app::item_dto::display_media_source_name;
#[cfg(test)]
pub(super) use emby_app::item_dto::{
    canonical_parent_thumb, is_emby_hd_width, movie_entity_unique_key,
};
pub(super) use emby_app::item_dto::{decode_jsonb_or_default, media_protocol_for_path};
pub use emby_app::item_dto::{
    normalize_media_sources, normalize_media_streams, row_to_dto, row_to_dto_with_server_id,
};

/// Builds a playable-item detail DTO from every physical version in its
/// client-visible group. The requested physical item remains the DTO's `Id`,
/// while every selectable source retains the version ID that owns it.
pub(super) fn playable_item_dto_with_server_id(
    representative: emby_db::models::MediaItemRow,
    mut versions: Vec<emby_db::models::MediaItemRow>,
    server_id: Option<&str>,
) -> Option<BaseItemDto> {
    versions.sort_by_key(|row| row.id);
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
    let permit = state.acquire_item_dto_permit().await?;
    let server_id = server_id.map(str::to_owned);
    let fields = fields.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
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
pub(super) fn shared_item_detail_cache_key(item_id: i64) -> String {
    format!("item-detail:shared:{item_id}")
}

pub(super) fn user_item_detail_cache_key(item_id: i64) -> String {
    format!("item-detail:user:{item_id}")
}

pub(super) fn local_user_item_detail_cache_key(user_id: Uuid, item_id: i64) -> String {
    format!("item-detail:local:user:{user_id}:{item_id}")
}

pub(super) fn supports_shared_item_detail_cache(item_type: &str) -> bool {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer")
}

async fn cached_shared_item_detail(
    state: &ApiState,
    cache_key: &str,
    cache_epoch: u64,
    row: &emby_db::models::MediaItemRow,
) -> Option<Value> {
    let value = if let Some(value) = state.cached_item_detail_locally(cache_key) {
        value
    } else {
        let value = state.cached_media_read_json(cache_key).await?;
        if state.media_read_cache_epoch() == cache_epoch {
            state.cache_item_detail_locally(
                cache_key.to_owned(),
                value.clone(),
                ITEM_DETAIL_USER_CACHE_TTL,
            );
        }
        value
    };
    // A cached metadata projection must not suppress a later retry of an
    // incomplete technical probe. The queue is single-flight, so this is only
    // bookkeeping while another probe is already active.
    crate::routes::media_info::queue_missing_playback_media_info(state, std::slice::from_ref(row))
        .await;
    Some(value)
}

pub(super) async fn item_detail_payload(
    state: &ApiState,
    cache_epoch: u64,
    row: emby_db::models::MediaItemRow,
) -> AppResult<Value> {
    if !supports_shared_item_detail_cache(&row.r#type) {
        return build_item_detail_payload(state, row).await;
    }
    let cache_key = shared_item_detail_cache_key(row.id);
    if let Some(value) = cached_shared_item_detail(state, &cache_key, cache_epoch, &row).await {
        return Ok(value);
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone());
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = cached_shared_item_detail(state, &cache_key, cache_epoch, &row).await {
        return Ok(value);
    }
    let row_id = row.id;
    let value = build_item_detail_payload(state, row).await?;
    if state.media_read_cache_epoch() == cache_epoch {
        state
            .cache_item_detail_json(row_id, &cache_key, &value, ITEM_DETAIL_SHARED_CACHE_TTL)
            .await;
    }
    if state.media_read_cache_epoch() == cache_epoch {
        state.cache_item_detail_locally(cache_key, value.clone(), ITEM_DETAIL_SHARED_CACHE_TTL);
    }
    Ok(value)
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
    item_id: i64,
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
