//! TV folder counts/metadata, root library browsing, collections, playlists, and NextUp.

use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::ItemQuery;
use emby_dto::base_item::{BaseItemDto, BaseItemPerson};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

use super::dto::{rows_to_list_dtos_off_thread, stable_tag};
use super::people::normalize_people_for_item;
use super::projection::{
    ItemProjection, apply_image_options_to_values, project_item_dto_with_image_options,
    project_items_with_image_options, projection_keys, requested_fields,
};
use super::query::{
    ItemsQuery, RequestedItemId, SystemRootItem, csv_values, requested_is_folder,
    root_total_record_count,
};
use super::user_data::{
    apply_user_download_policy_to_items, attach_user_data_to_items, collection_user_data,
};
use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::{parse_emby_path_user_id, visible_library_ids};
use crate::routes::images::library_primary_image_tags;
use crate::routes::library::emby_date;
use crate::state::ApiState;

/// Options controlling list-level DTO enrichment and Emby field projection.
#[derive(Debug, Clone, Copy)]
pub struct ItemListOptions<'a> {
    pub projection: ItemProjection,
    pub fields: Option<&'a str>,
    pub enable_images: Option<bool>,
    pub enable_image_types: Option<&'a str>,
    pub image_type_limit: Option<i32>,
    pub enable_user_data: Option<bool>,
    pub include_tv_counts: bool,
}

/// Unified list-finalization pipeline: enriches TV folder metadata and parent
/// Series artwork, attaches per-user `UserData` (or download policy), and
/// projects to the requested Emby wire shape.
pub async fn finalize_item_list(
    state: &ApiState,
    mut items: Vec<BaseItemDto>,
    user_id: Uuid,
    options: ItemListOptions<'_>,
) -> AppResult<Vec<Value>> {
    attach_tv_folder_metadata_for_projection(
        state,
        &mut items,
        options.projection,
        options.fields,
        options.enable_images,
    )
    .await?;
    if options.enable_user_data != Some(false) {
        attach_user_data_to_items(state, &mut items, user_id).await?;
        if options.include_tv_counts {
            attach_tv_folder_counts(state, &mut items, user_id).await?;
        }
    } else {
        apply_user_download_policy_to_items(state, &mut items, user_id).await?;
    }
    Ok(project_items_with_image_options(
        items,
        options.projection,
        options.fields,
        options.enable_images,
        options.enable_image_types,
        options.image_type_limit,
    ))
}

pub async fn attach_tv_folder_metadata(
    state: &ApiState,
    items: &mut [BaseItemDto],
) -> AppResult<()> {
    attach_tv_folder_metadata_opts(state, items, true, true, true, true).await
}

pub async fn attach_tv_folder_metadata_for_projection(
    state: &ApiState,
    items: &mut [BaseItemDto],
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
) -> AppResult<()> {
    let mut has_series = false;
    let mut has_season = false;
    let mut has_episode = false;
    for item in items.iter() {
        match item.item_type.as_deref() {
            Some("Series") => has_series = true,
            Some("Season") => has_season = true,
            Some("Episode") => has_episode = true,
            _ => {}
        }
    }
    if !has_series && !has_season && !has_episode {
        return Ok(());
    }

    let allow_images = matches!(projection, ItemProjection::Detail) || enable_images != Some(false);
    let mut need_path = false;
    let mut need_people = false;
    let mut need_backdrops = false;
    let mut need_parent_artwork = false;
    for item_type in [
        has_series.then_some("Series"),
        has_season.then_some("Season"),
        has_episode.then_some("Episode"),
    ]
    .into_iter()
    .flatten()
    {
        let allowed = projection_keys(projection, fields, item_type, true);
        if matches!(item_type, "Series" | "Season") && allowed.contains("Path") {
            need_path = true;
        }
        if item_type == "Series" && allowed.contains("People") {
            need_people = true;
        }
        if item_type == "Series" && allow_images && allowed.contains("BackdropImageTags") {
            need_backdrops = true;
        }
        if matches!(item_type, "Season" | "Episode")
            && ((allow_images
                && (allowed.contains("SeriesPrimaryImageTag")
                    || allowed.contains("ParentPrimaryImageTag")
                    || allowed.contains("ParentLogoImageTag")
                    || allowed.contains("ParentBackdropItemId")
                    || allowed.contains("ParentThumbImageTag")))
                || allowed.contains("SeriesName"))
        {
            need_parent_artwork = true;
        }
    }

    attach_tv_folder_metadata_opts(
        state,
        items,
        need_path,
        need_people,
        need_backdrops,
        need_parent_artwork,
    )
    .await
}

async fn attach_tv_folder_metadata_opts(
    state: &ApiState,
    items: &mut [BaseItemDto],
    need_path: bool,
    need_people: bool,
    need_backdrops: bool,
    need_parent_artwork: bool,
) -> AppResult<()> {
    for item in items.iter_mut() {
        if item.item_type.as_deref() == Some("Season") {
            item.people.clear();
        }
    }
    if need_parent_artwork {
        attach_parent_series_artwork(state, items).await?;
    }
    if !need_path && !need_people && !need_backdrops {
        return Ok(());
    }

    let mut path_public_ids: Vec<(i64, &str)> = Vec::new();
    let mut backdrop_public_ids: Vec<i64> = Vec::new();
    let mut people_public_ids: Vec<i64> = Vec::new();
    for item in items.iter() {
        let Some(item_type) = item.item_type.as_deref() else {
            continue;
        };
        if !matches!(item_type, "Series" | "Season") {
            continue;
        }
        let Some(public_id) = item.id.as_deref().and_then(|id| id.parse::<i64>().ok()) else {
            continue;
        };
        if need_path && item.path.as_deref().unwrap_or_default().is_empty() {
            path_public_ids.push((public_id, item_type));
        }
        if item_type == "Series" {
            if need_backdrops && item.backdrop_image_tags.is_empty() {
                backdrop_public_ids.push(public_id);
            }
            if need_people && item.people.is_empty() {
                people_public_ids.push(public_id);
            }
        }
    }
    if path_public_ids.is_empty() && backdrop_public_ids.is_empty() && people_public_ids.is_empty()
    {
        return Ok(());
    }

    let mut public_ids: Vec<i64> = path_public_ids
        .iter()
        .map(|(id, _)| *id)
        .chain(backdrop_public_ids.iter().copied())
        .chain(people_public_ids.iter().copied())
        .collect();
    public_ids.sort_unstable();
    public_ids.dedup();
    let item_ids =
        emby_db::repo::public_ids::resolve_media_versions(&state.db, &public_ids).await?;

    let mut series_path_ids: Vec<Uuid> = Vec::new();
    let mut season_path_ids: Vec<Uuid> = Vec::new();
    for (public_id, item_type) in path_public_ids {
        if let Some(&item_id) = item_ids.get(&public_id) {
            if item_type == "Series" {
                series_path_ids.push(item_id);
            } else {
                season_path_ids.push(item_id);
            }
        }
    }
    series_path_ids.sort_unstable();
    series_path_ids.dedup();
    season_path_ids.sort_unstable();
    season_path_ids.dedup();

    let child_paths = emby_db::repo::items::get_tv_folder_child_paths(
        &state.db,
        &series_path_ids,
        &season_path_ids,
    )
    .await?;

    let mut backdrop_series_ids: Vec<Uuid> = backdrop_public_ids
        .into_iter()
        .filter_map(|id| item_ids.get(&id).copied())
        .collect();
    backdrop_series_ids.sort_unstable();
    backdrop_series_ids.dedup();
    let backdrop_tags_by_series =
        emby_db::repo::items::get_series_backdrop_tags(&state.db, &backdrop_series_ids).await?;

    let mut people_series_ids: Vec<Uuid> = people_public_ids
        .into_iter()
        .filter_map(|id| item_ids.get(&id).copied())
        .collect();
    people_series_ids.sort_unstable();
    people_series_ids.dedup();
    let people_rows =
        emby_db::repo::items::get_series_child_people(&state.db, &people_series_ids).await?;
    let mut people_by_series: HashMap<Uuid, Vec<Value>> = HashMap::new();
    for (item_id, people) in people_rows {
        people_by_series.entry(item_id).or_default().push(people);
    }

    for item in items {
        let Some(item_type) = item.item_type.as_deref() else {
            continue;
        };
        if !matches!(item_type, "Series" | "Season") {
            continue;
        }
        let Some(item_id) = item
            .id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| item_ids.get(&id))
            .copied()
        else {
            continue;
        };

        if need_path
            && item.path.as_deref().unwrap_or_default().is_empty()
            && let Some(Some(path)) = child_paths.get(&item_id)
        {
            item.path = folder_path_from_episode_path(path, item_type);
        }

        if item_type == "Series"
            && need_backdrops
            && item.backdrop_image_tags.is_empty()
            && let Some(tags) = backdrop_tags_by_series.get(&item_id)
            && !tags.is_empty()
        {
            item.backdrop_image_tags = tags.clone();
        }

        if item_type == "Series" && need_people && item.people.is_empty() {
            item.people =
                folder_people_from_values(people_by_series.remove(&item_id).unwrap_or_default());
        }
    }
    Ok(())
}

/// Batch-inherit parent Series artwork (`SeriesPrimaryImageTag`, `ParentLogo*`,
/// `ParentBackdrop*`, `ParentThumb*`) onto Season and Episode DTOs so artwork
/// updates on a Series propagate immediately without stale `extra_data` copies.
async fn attach_parent_series_artwork(
    state: &ApiState,
    items: &mut [BaseItemDto],
) -> AppResult<()> {
    let mut series_public_ids: Vec<i64> = Vec::new();
    for item in items.iter() {
        if !matches!(item.item_type.as_deref(), Some("Season" | "Episode")) {
            continue;
        }
        let missing_any = item.series_primary_image_tag.is_none()
            || item.parent_logo_image_tag.is_none()
            || item.parent_backdrop_item_id.is_none()
            || item.parent_backdrop_image_tags.is_empty()
            || item.parent_thumb_image_tag.is_none()
            || item.series_name.is_none();
        if !missing_any {
            continue;
        }
        if let Some(series_pub_id) = item
            .series_id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
        {
            series_public_ids.push(series_pub_id);
        }
    }
    if series_public_ids.is_empty() {
        return Ok(());
    }
    series_public_ids.sort_unstable();
    series_public_ids.dedup();

    let series_rows =
        emby_db::repo::items::get_by_public_ids(&state.db, &series_public_ids).await?;
    let series_by_public_id: HashMap<i64, (String, HashMap<String, String>, Vec<String>)> =
        series_rows
            .into_iter()
            .map(|row| {
                let image_tags: HashMap<String, String> =
                    serde_json::from_value(row.image_tags).unwrap_or_default();
                let backdrops: Vec<String> =
                    serde_json::from_value(row.backdrop_image_tags).unwrap_or_default();
                (row.public_id, (row.name, image_tags, backdrops))
            })
            .collect();

    for item in items.iter_mut() {
        if !matches!(item.item_type.as_deref(), Some("Season" | "Episode")) {
            continue;
        }
        let Some(series_pub_id) = item
            .series_id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
        else {
            continue;
        };
        let Some((series_name, image_tags, backdrops)) = series_by_public_id.get(&series_pub_id)
        else {
            continue;
        };
        let series_id_str = series_pub_id.to_string();

        if item.series_name.is_none() && !series_name.is_empty() {
            item.series_name = Some(series_name.clone());
        }
        if item.series_primary_image_tag.is_none()
            && let Some(primary_tag) = image_tags.get("Primary")
        {
            item.series_primary_image_tag = Some(primary_tag.clone());
            if item.parent_primary_image_tag.is_none() {
                item.parent_primary_image_item_id = Some(series_id_str.clone());
                item.parent_primary_image_tag = Some(primary_tag.clone());
            }
        }
        if item.parent_logo_image_tag.is_none()
            && let Some(logo_tag) = image_tags.get("Logo")
        {
            item.parent_logo_item_id = Some(series_id_str.clone());
            item.parent_logo_image_tag = Some(logo_tag.clone());
        }
        if !backdrops.is_empty() {
            if item.parent_backdrop_item_id.is_none() {
                item.parent_backdrop_item_id = Some(series_id_str.clone());
            }
            if item.parent_backdrop_image_tags.is_empty() {
                item.parent_backdrop_image_tags = backdrops.clone();
            }
        }
        if item.parent_thumb_image_tag.is_none()
            && let Some(thumb_tag) = image_tags.get("Thumb")
            && image_tags.get("Primary") != Some(thumb_tag)
        {
            item.parent_thumb_item_id = Some(series_id_str);
            item.parent_thumb_image_tag = Some(thumb_tag.clone());
        }
    }
    Ok(())
}

pub(super) fn folder_people_from_values(values: Vec<Value>) -> Vec<BaseItemPerson> {
    let mut seen = HashSet::new();
    let mut people = Vec::new();
    for value in values {
        let parsed: Vec<BaseItemPerson> = serde_json::from_value(value).unwrap_or_default();
        for person in normalize_people_for_item("Episode", parsed) {
            let key = format!(
                "{}|{}|{}|{}",
                person.id.as_deref().unwrap_or_default(),
                person.name.as_deref().unwrap_or_default(),
                person.person_type.as_deref().unwrap_or_default(),
                person.role.as_deref().unwrap_or_default()
            );
            if seen.insert(key) {
                people.push(person);
            }
        }
    }
    people
}

pub(super) fn folder_path_from_episode_path(path: &str, item_type: &str) -> Option<String> {
    let parent = std::path::Path::new(path).parent()?;
    let folder = if item_type == "Series"
        && parent
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(looks_like_season_folder)
    {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    Some(folder.to_string_lossy().to_string())
}

pub(super) fn looks_like_season_folder(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "season"
        || lower.starts_with("season ")
        || lower.starts_with("season.")
        || lower.starts_with("season-")
        || lower.starts_with("第")
        || (lower.starts_with('s')
            && lower[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()))
}

pub(super) async fn attach_folder_runtime_ticks(
    state: &ApiState,
    items: &mut [BaseItemDto],
) -> AppResult<()> {
    let candidates: Vec<(i64, &str)> = items
        .iter()
        .filter(|item| item.run_time_ticks.is_none())
        .filter_map(|item| {
            let item_type = item.item_type.as_deref()?;
            matches!(item_type, "Series" | "Season")
                .then_some((item.id.as_deref()?.parse().ok()?, item_type))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let public_ids: Vec<i64> = candidates.iter().map(|(id, _)| *id).collect();
    let item_ids =
        emby_db::repo::public_ids::resolve_media_versions(&state.db, &public_ids).await?;
    let mut series_ids: Vec<Uuid> = Vec::new();
    let mut season_ids: Vec<Uuid> = Vec::new();
    for (id, item_type) in &candidates {
        if let Some(&item_id) = item_ids.get(id) {
            if *item_type == "Series" {
                series_ids.push(item_id);
            } else {
                season_ids.push(item_id);
            }
        }
    }
    series_ids.sort_unstable();
    series_ids.dedup();
    season_ids.sort_unstable();
    season_ids.dedup();
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(());
    }

    let runtimes =
        emby_db::repo::items::get_tv_folder_avg_runtimes(&state.db, &series_ids, &season_ids)
            .await?;

    for item in items {
        if item.run_time_ticks.is_some() {
            continue;
        }
        if let Some(runtime) = item
            .id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| item_ids.get(&id))
            .and_then(|id| runtimes.get(id))
        {
            item.run_time_ticks = *runtime;
        }
    }
    Ok(())
}

pub(crate) async fn attach_tv_folder_counts(
    state: &ApiState,
    items: &mut [BaseItemDto],
    user_id: Uuid,
) -> AppResult<()> {
    let candidates: Vec<(i64, &str)> = items
        .iter()
        .filter_map(|item| {
            let item_type = item.item_type.as_deref()?;
            matches!(item_type, "Series" | "Season")
                .then_some((item.id.as_deref()?.parse().ok()?, item_type))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let mut public_ids: Vec<i64> = candidates.iter().map(|(id, _)| *id).collect();
    public_ids.sort_unstable();
    public_ids.dedup();
    let item_ids =
        emby_db::repo::public_ids::resolve_media_versions(&state.db, &public_ids).await?;
    let mut series_ids: Vec<Uuid> = Vec::new();
    let mut season_ids: Vec<Uuid> = Vec::new();
    for (id, item_type) in &candidates {
        if let Some(&item_id) = item_ids.get(id) {
            if *item_type == "Series" {
                series_ids.push(item_id);
            } else {
                season_ids.push(item_id);
            }
        }
    }
    series_ids.sort_unstable();
    series_ids.dedup();
    season_ids.sort_unstable();
    season_ids.dedup();
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(());
    }

    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let counts = emby_db::repo::items::get_tv_folder_counts(
        &state.db,
        &series_ids,
        &season_ids,
        user_id,
        access.visibility_policy(),
    )
    .await?;

    for item in items {
        let Some(item_id) = item
            .id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| item_ids.get(&id))
        else {
            continue;
        };
        let Some(count) = counts.get(item_id) else {
            continue;
        };
        let total_episodes = match item.item_type.as_deref() {
            Some("Season") => {
                item.child_count = Some(count.child_count as i32);
                item.recursive_item_count = Some(count.recursive_item_count as i32);
                count.recursive_item_count
            }
            Some("Series") => {
                item.child_count = Some(count.series_season_count as i32);
                item.recursive_item_count = Some(count.series_episode_count as i32);
                count.series_episode_count
            }
            _ => continue,
        };
        set_tv_folder_user_data(item, total_episodes, count.unplayed_item_count as i32);
    }
    Ok(())
}

pub(super) fn set_tv_folder_user_data(
    item: &mut BaseItemDto,
    total_episodes: i64,
    unplayed_count: i32,
) {
    let all_played = total_episodes > 0 && unplayed_count == 0;
    let value = item.user_data.get_or_insert_with(|| {
        json!({
            "PlaybackPositionTicks": 0,
            "PlayCount": 0,
            "IsFavorite": false,
            "Played": all_played,
        })
    });
    if let Some(object) = value.as_object_mut() {
        object.insert("UnplayedItemCount".into(), json!(unplayed_count));
        object.insert("Played".into(), json!(all_played));
    }
}

pub async fn apply_parent_or_library_filter(
    state: &ApiState,
    query: &mut ItemQuery,
    id: &str,
    recursive: bool,
) -> AppResult<Option<String>> {
    let Some(parsed) =
        crate::middleware::public_ids::resolve_optional_parent_id(&state.inner, Some(id)).await?
    else {
        return Ok(None);
    };
    let cached_kind = state
        .inner
        .media_resource_kinds
        .get(&parsed)
        .map(|kind| *kind);

    if !matches!(
        cached_kind,
        Some(
            emby_core::state::MediaResourceKind::MediaVersion
                | emby_core::state::MediaResourceKind::Collection
                | emby_core::state::MediaResourceKind::Playlist
        )
    ) && let Some(lib) = emby_db::repo::libraries::get_by_id(&state.db, parsed).await?
    {
        state
            .inner
            .cache_media_resource_kind(parsed, emby_core::state::MediaResourceKind::Library);
        query.library_id = Some(parsed);
        let library_type = lib.r#type.clone();
        if !recursive {
            query.item_type = match library_type.as_str() {
                "movies" => Some("Movie".into()),
                "tvshows" => Some("Series".into()),
                _ => query.item_type.take(),
            };
        }
        return Ok(Some(library_type));
    }

    if !matches!(
        cached_kind,
        Some(
            emby_core::state::MediaResourceKind::Library
                | emby_core::state::MediaResourceKind::Collection
                | emby_core::state::MediaResourceKind::Playlist
        )
    ) && let Some(parent) = emby_db::repo::items::get_by_id(&state.db, parsed).await?
    {
        state
            .inner
            .cache_media_resource_kind(parsed, emby_core::state::MediaResourceKind::MediaVersion);
        if recursive {
            match parent.r#type.as_str() {
                "Series" => {
                    query.series_id = Some(parsed);
                    if query
                        .sort_by
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or_default()
                        .is_empty()
                    {
                        query.sort_by = Some("SeriesPresentation".into());
                    }
                    return Ok(None);
                }
                "Season" => {
                    query.season_id = Some(parsed);
                    return Ok(None);
                }
                _ => {}
            }
        }
        query.parent_id = Some(parsed);
        return Ok(None);
    }

    query.parent_id = Some(parsed);
    Ok(None)
}

pub(super) fn apply_root_library_browse_type(
    query: &mut ItemQuery,
    library_type: Option<&str>,
    search_term: Option<&str>,
    recursive: bool,
) {
    if recursive
        || search_term
            .map(str::trim)
            .is_some_and(|term| !term.is_empty())
        || query.ids.as_ref().is_some_and(|ids| !ids.is_empty())
    {
        return;
    }

    let root_type = match library_type {
        Some("movies") => "Movie",
        Some("tvshows") => "Series",
        _ => return,
    };

    if query.item_type.is_none() && query.item_types.is_none() {
        query.item_type = Some(root_type.into());
        return;
    }

    if query.item_type.is_some() {
        return;
    }

    let Some(types) = query.item_types.as_ref() else {
        return;
    };
    if types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case(root_type))
        && types.len() > 1
    {
        query.item_type = Some(root_type.into());
        query.item_types = None;
    }
}

pub(super) fn is_root_items_request(query: &ItemsQuery, recursive: bool) -> bool {
    !recursive
        && query.ids.is_none()
        && query
            .search_term
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        && query.person_ids.is_none()
        && query.persons.is_none()
        && query.is_played.is_none()
        && query.is_favorite.is_none()
        && query.is_hd.is_none()
        && query.is_locked.is_none()
        && query.any_provider_id_equals.is_none()
        && query.years.is_none()
        && query.has_tmdb_id.is_none()
        && query.has_tvdb_id.is_none()
        && query.has_imdb_id.is_none()
        && query.has_overview.is_none()
        && query.has_official_rating.is_none()
        && query.has_parental_rating.is_none()
        && query.is_special_season.is_none()
        && query.is_unaired.is_none()
        && query.has_subtitles.is_none()
        && query.min_premiere_date.is_none()
        && query.max_premiere_date.is_none()
        && query.name_less_than.is_none()
        && query.parent_index_number.is_none()
        && query.audio_codecs.is_none()
        && query.subtitle_codecs.is_none()
}

/// A user-scoped non-recursive request is a browse of the user's library
/// roots. Emby ignores regular item filters in this shape; only an explicit
/// child scope or `Ids` item selection turns it into an item query.
pub(super) fn is_user_root_items_request(query: &ItemsQuery, recursive: bool) -> bool {
    !recursive && query.ids.is_none()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RootBrowseMode {
    /// Preserve the caller's normal global-vs-user root projection.
    Default,
    /// Emby's virtual `AggregateFolder` (public ID 1), whose children are
    /// plain `Folder` DTOs even for a user-scoped query.
    AggregateFolder,
    /// Emby's virtual `UserRootFolder` (public ID 2), whose children are
    /// `CollectionFolder` DTOs even on the unscoped `/Items` route.
    UserRootFolder,
}

/// Resolves the root-browse behavior of a non-recursive `ParentId` without
/// confusing Emby's virtual root IDs with a persisted media ID. An unknown
/// numeric or UUID parent is a root browse on Emby; a non-resource token is a
/// GUID parse failure. Existing persisted parents remain normal child scopes.
pub(super) async fn root_browse_mode(
    state: &ApiState,
    parent_id: Option<&str>,
) -> AppResult<Option<RootBrowseMode>> {
    let Some(raw_parent_id) = parent_id else {
        return Ok(Some(RootBrowseMode::Default));
    };
    let parent_id = raw_parent_id.trim();
    if parent_id.is_empty() || parent_id == "0" {
        return Ok(Some(RootBrowseMode::Default));
    }
    match parent_id {
        "1" => return Ok(Some(RootBrowseMode::AggregateFolder)),
        "2" => return Ok(Some(RootBrowseMode::UserRootFolder)),
        // Live TV's virtual view is intentionally outside Linlang's video
        // scope. Let its dedicated unsupported path retain normal handling.
        "3" => return Ok(None),
        _ => {}
    }
    if parent_id.parse::<i64>().is_ok() {
        return Ok(Some(RootBrowseMode::Default));
    }
    let parsed = Uuid::parse_str(parent_id).map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })?;
    if parsed.is_nil() {
        return Ok(Some(RootBrowseMode::Default));
    }
    let exists = emby_db::repo::libraries::get_by_id(&state.db, parsed)
        .await?
        .is_some()
        || emby_db::repo::items::get_by_id(&state.db, parsed)
            .await?
            .is_some()
        || emby_db::repo::collections::get_by_id(&state.db, parsed)
            .await?
            .is_some()
        || emby_db::repo::playlists::get_by_id(&state.db, parsed)
            .await?
            .is_some();
    Ok((!exists).then_some(RootBrowseMode::Default))
}

/// The unscoped `/Items` root is made of `Folder` entries. `IncludeItemTypes`
/// and `IsFolder` are evaluated against those synthetic roots after they have
/// been built; an explicit include list takes precedence over excludes.
pub(super) fn filter_global_root_items(items: &mut Vec<Value>, query: &ItemsQuery) {
    let include_types = csv_values(query.include_item_types.as_deref());
    if !include_types.is_empty() {
        items.retain(|item| {
            item.get("Type")
                .and_then(Value::as_str)
                .is_some_and(|item_type| {
                    include_types
                        .iter()
                        .any(|include_type| item_type.eq_ignore_ascii_case(include_type))
                })
        });
        return;
    }

    if query.is_folder == Some(false) {
        items.clear();
        return;
    }

    let exclude_types = csv_values(query.exclude_item_types.as_deref());
    if exclude_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Folder"))
    {
        // The only remaining reference item is the Live TV view. Linlang does
        // not support that explicitly excluded subsystem, so the video-only
        // root is empty.
        items.clear();
    }
}

pub(super) fn root_folder_total(total: i32, query: &ItemsQuery) -> i32 {
    let mut representative_items = vec![json!({ "Type": "Folder" })];
    filter_global_root_items(&mut representative_items, query);
    if representative_items.is_empty() {
        0
    } else {
        total
    }
}

/// Projects the minimal DTO that Emby returns when a virtual root is selected
/// through the unscoped `Ids` query. It is intentionally not the richer
/// user-root detail DTO used by `/Users/{UserId}/Items/{Id}`.
pub(super) fn selected_system_root_items(
    state: &ApiState,
    requested_ids: &[RequestedItemId],
    query: &ItemsQuery,
) -> Vec<Value> {
    let requested_fields = requested_fields(query.fields.as_deref());
    let mut seen = HashSet::new();
    let mut items = requested_ids
        .iter()
        .filter_map(|requested| match requested {
            RequestedItemId::SystemRoot(root)
                if seen.insert(root.id()) && system_root_matches_items_query(*root, query) =>
            {
                let mut item = Map::new();
                item.insert("Name".into(), json!(root.name()));
                item.insert("ServerId".into(), json!(state.config.server_id));
                item.insert("Id".into(), json!(root.id()));
                item.insert("IsFolder".into(), json!(true));
                item.insert("Type".into(), json!(root.item_type()));
                if requested_fields.contains("candownload") {
                    item.insert("CanDownload".into(), json!(false));
                }
                item.insert("ImageTags".into(), json!({}));
                item.insert("BackdropImageTags".into(), json!([]));
                Some(Value::Object(item))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    apply_image_options_to_values(
        &mut items,
        query.enable_images,
        query.enable_image_types.as_deref(),
        query.image_type_limit,
    );
    items
}

pub(super) fn system_root_matches_items_query(root: SystemRootItem, query: &ItemsQuery) -> bool {
    if query
        .search_term
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || requested_is_folder(query) == Some(false)
    {
        return false;
    }

    let include_types = csv_values(query.include_item_types.as_deref());
    if !include_types.is_empty()
        && !include_types
            .iter()
            .any(|item_type| item_type.eq_ignore_ascii_case(root.item_type()))
    {
        return false;
    }

    !csv_values(query.exclude_item_types.as_deref())
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case(root.item_type()))
}

pub(super) async fn root_items_response(
    state: &ApiState,
    visibility_user_id: Uuid,
    requested_user_context: bool,
    root_mode: RootBrowseMode,
    q: &ItemsQuery,
) -> AppResult<Json<Value>> {
    let is_user_context = match root_mode {
        RootBrowseMode::Default => requested_user_context,
        RootBrowseMode::AggregateFolder => false,
        RootBrowseMode::UserRootFolder => true,
    };
    let include_user_data = requested_user_context && q.enable_user_data != Some(false);
    let mut items = root_folder_items(
        state,
        Some(visibility_user_id),
        is_user_context,
        include_user_data,
        q.start_index.unwrap_or(0),
        q.limit,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    )
    .await?;
    let total = visible_library_count(state, Some(visibility_user_id)).await?;
    let total = if is_user_context {
        total
    } else {
        filter_global_root_items(&mut items, q);
        root_folder_total(total, q)
    };
    let total = root_total_record_count(q, total, items.len(), is_user_context);
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total,
    })))
}

pub(super) async fn root_folder_items(
    state: &ApiState,
    visibility_user_id: Option<Uuid>,
    is_user_context: bool,
    include_user_data: bool,
    start_index: i64,
    limit: Option<i64>,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<Vec<Value>> {
    let requested_fields = requested_fields(fields);
    let mut libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    if let Some(user_id) = visibility_user_id {
        let allowed: HashSet<Uuid> = visible_library_ids(state, user_id)
            .await?
            .into_iter()
            .collect();
        libraries.retain(|library| allowed.contains(&library.id));
    }
    let total = libraries.len();
    let start = start_index.max(0) as usize;
    let take = limit
        .unwrap_or_else(|| total.saturating_sub(start) as i64)
        .max(0) as usize;
    let page_libraries: Vec<_> = libraries.into_iter().skip(start).take(take).collect();
    let primary_image_tags = if enable_images != Some(false) {
        library_primary_image_tags(
            state,
            &page_libraries
                .iter()
                .map(|library| library.id)
                .collect::<Vec<_>>(),
        )
        .await?
    } else {
        HashMap::new()
    };
    let root_child_counts = if requested_fields.contains("childcount") {
        library_root_child_counts(state, visibility_user_id, &page_libraries).await?
    } else {
        HashMap::new()
    };

    let mut items = Vec::with_capacity(page_libraries.len());
    for library in page_libraries {
        let mut item = Map::new();
        item.insert("Name".into(), json!(library.name));
        item.insert("ServerId".into(), json!(state.config.server_id));
        item.insert("Id".into(), json!(library.public_id.to_string()));
        item.insert("IsFolder".into(), json!(true));
        item.insert(
            "Type".into(),
            json!(if is_user_context {
                "CollectionFolder"
            } else {
                "Folder"
            }),
        );
        // The generic root path still presents libraries as folders, but
        // Emby includes their stable library identity and collection type in
        // both generic and user-scoped responses.
        item.insert("Guid".into(), json!(library.id.simple().to_string()));
        item.insert("CollectionType".into(), json!(library.r#type));
        if requested_fields.contains("candownload") {
            item.insert("CanDownload".into(), json!(false));
        }
        if requested_fields.contains("childcount") {
            item.insert(
                "ChildCount".into(),
                json!(root_child_counts.get(&library.id).copied().unwrap_or(0)),
            );
        }
        if include_user_data {
            let user_data = if is_user_context {
                json!({
                    "PlaybackPositionTicks": 0,
                    "IsFavorite": false,
                    "Played": false,
                })
            } else {
                json!({
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": false,
                    "Played": false,
                })
            };
            item.insert("UserData".into(), user_data);
        }
        if enable_images != Some(false) {
            let image_tags = primary_image_tags
                .get(&library.id)
                .map(|tag| json!({ "Primary": tag }))
                .unwrap_or_else(|| json!({}));
            item.insert("ImageTags".into(), image_tags);
            item.insert("BackdropImageTags".into(), json!([]));
        }
        items.push(Value::Object(item));
    }
    apply_image_options_to_values(
        &mut items,
        enable_images,
        enable_image_types,
        image_type_limit,
    );
    Ok(items)
}

pub(super) async fn library_root_child_counts(
    state: &ApiState,
    visibility_user_id: Option<Uuid>,
    libraries: &[emby_db::models::LibraryRow],
) -> AppResult<HashMap<Uuid, i64>> {
    if libraries.is_empty() {
        return Ok(HashMap::new());
    }
    let access = match visibility_user_id {
        Some(user_id) => {
            Some(crate::routes::access::UserAccessContext::load(state, user_id).await?)
        }
        None => None,
    };
    let policy = access
        .as_ref()
        .map(crate::routes::access::UserAccessContext::visibility_policy)
        .unwrap_or_default();
    let library_ids: Vec<_> = libraries.iter().map(|library| library.id).collect();
    let mut cache_library_ids = library_ids.clone();
    cache_library_ids.sort_unstable();
    let mut cache_tags = policy.blocked_tags.unwrap_or_default().to_vec();
    cache_tags.sort();
    let cache_key = format!(
        "library-root-child-counts:{}:rating={:?}:tags={}:inc={}",
        hex::encode(sha2::Sha256::digest(
            cache_library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        )),
        policy.parental_rating_limit,
        cache_tags.join(","),
        policy.tag_blocking_mode_inclusive,
    );
    if let Some(counts) = cached_library_root_child_counts(state, &cache_key).await {
        return Ok(counts);
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone());
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(counts) = cached_library_root_child_counts(state, &cache_key).await {
        return Ok(counts);
    }
    let counts =
        emby_db::repo::items::get_library_root_entity_counts(&state.db, &library_ids, policy)
            .await?;
    let counts = libraries
        .iter()
        .map(|library| {
            let (movies, series, roots) = counts.get(&library.id).copied().unwrap_or_default();
            let count = match library.r#type.as_str() {
                "movies" => movies,
                "tvshows" => series,
                _ => roots,
            };
            (library.id, count)
        })
        .collect::<HashMap<_, _>>();
    let cached = Value::Object(
        counts
            .iter()
            .map(|(id, count)| (id.to_string(), json!(count)))
            .collect(),
    );
    state
        .cache_media_read_json(&cache_key, &cached, Duration::from_secs(60))
        .await;
    Ok(counts)
}

pub(super) async fn cached_library_root_child_counts(
    state: &ApiState,
    cache_key: &str,
) -> Option<HashMap<Uuid, i64>> {
    let value = state.cached_media_read_json(cache_key).await?;
    let object = value.as_object()?;
    Some(
        object
            .iter()
            .filter_map(|(id, count)| Some((Uuid::parse_str(id).ok()?, count.as_i64()?)))
            .collect(),
    )
}

pub(super) async fn visible_library_count(
    state: &ApiState,
    user_id: Option<Uuid>,
) -> AppResult<i32> {
    let libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    if let Some(user_id) = user_id {
        let allowed: HashSet<Uuid> = visible_library_ids(state, user_id)
            .await?
            .into_iter()
            .collect();
        Ok(libraries
            .iter()
            .filter(|library| allowed.contains(&library.id))
            .count() as i32)
    } else {
        Ok(libraries.len() as i32)
    }
}

pub(super) fn is_box_set_only_request(query: &ItemsQuery) -> bool {
    let item_types = csv_values(query.include_item_types.as_deref());
    item_types.len() == 1 && item_types[0].eq_ignore_ascii_case("BoxSet")
}

pub(super) fn is_playlist_only_request(query: &ItemsQuery) -> bool {
    let item_types = csv_values(query.include_item_types.as_deref());
    item_types.len() == 1 && item_types[0].eq_ignore_ascii_case("Playlist")
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn playlist_folder_items(
    state: &ApiState,
    owner_user_id: Uuid,
    start_index: i64,
    limit: Option<i64>,
    requested_ids: &[Uuid],
    restrict_to_requested_ids: bool,
    excluded_tokens: &[String],
    search_term: Option<&str>,
    sort_by: Option<&str>,
    sort_order: Option<&str>,
    is_folder: Option<bool>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<(Vec<Value>, i32)> {
    if is_folder == Some(false) {
        return Ok((Vec::new(), 0));
    }
    let (enable_chinese_search, enable_pinyin_sort) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.enable_chinese_search,
            rt.enhancements.enable_pinyin_sort,
        )
    };
    let search_term = search_term.map(str::trim).filter(|term| !term.is_empty());
    let mut rows = emby_db::repo::playlists::get_by_user(&state.db, owner_user_id).await?;
    rows.retain(|row| {
        let pub_id_str = row.public_id.to_string();
        let uuid_str = row.id.to_string();
        let simple_uuid = row.id.simple().to_string();
        let not_excluded = excluded_tokens.is_empty()
            || !excluded_tokens.iter().any(|tok| {
                tok == &pub_id_str
                    || tok.eq_ignore_ascii_case(&uuid_str)
                    || tok.eq_ignore_ascii_case(&simple_uuid)
            });
        not_excluded
            && (!restrict_to_requested_ids || requested_ids.contains(&row.id))
            && search_term.is_none_or(|term| {
                if enable_chinese_search {
                    emby_core::chinese::matches_chinese_search(&[Some(row.name.as_str())], term)
                } else {
                    row.name.to_lowercase().contains(&term.to_lowercase())
                }
            })
    });
    let sort_keys: HashMap<Uuid, String> = rows
        .iter()
        .map(|row| {
            let key = if enable_pinyin_sort {
                emby_core::chinese::pinyin_sort_key(&row.name, None)
            } else {
                row.name.to_lowercase()
            };
            (row.id, key)
        })
        .collect();
    let sort_spec = emby_db::repo::items::SortSpec::parse(sort_by, sort_order);
    let sort_by_date_created = sort_spec.is_primary_date_created();
    let descending = sort_spec.primary_direction.is_descending();
    rows.sort_by(|left, right| {
        let left_key = sort_keys
            .get(&left.id)
            .map(String::as_str)
            .unwrap_or(left.name.as_str());
        let right_key = sort_keys
            .get(&right.id)
            .map(String::as_str)
            .unwrap_or(right.name.as_str());
        let ordering = if sort_by_date_created {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left_key.cmp(right_key))
        } else {
            left_key.cmp(right_key)
        };
        if descending {
            ordering.reverse()
        } else {
            ordering
        }
    });
    let total = rows.len() as i32;
    let start = start_index.max(0) as usize;
    let take = limit
        .unwrap_or_else(|| total.saturating_sub(start as i32) as i64)
        .max(0) as usize;
    let mut items = rows
        .into_iter()
        .skip(start)
        .take(take)
        .map(|row| {
            let item = json!({
                "Name": row.name,
                "ServerId": state.config.server_id,
                "Id": row.public_id.to_string(),
                "IsFolder": true,
                "Type": "Playlist",
                "ImageTags": {},
                "BackdropImageTags": [],
            });
            item
        })
        .collect::<Vec<_>>();
    apply_image_options_to_values(
        &mut items,
        enable_images,
        enable_image_types,
        image_type_limit,
    );
    Ok((items, total))
}

pub(super) fn collection_type_is_allowed(query: &ItemsQuery) -> bool {
    let included = csv_values(query.include_item_types.as_deref());
    let excluded = csv_values(query.exclude_item_types.as_deref());
    (included.is_empty()
        || included
            .iter()
            .any(|item_type| item_type.eq_ignore_ascii_case("BoxSet")))
        && !excluded
            .iter()
            .any(|item_type| item_type.eq_ignore_ascii_case("BoxSet"))
}

pub(super) async fn collections_requested_by_id(
    state: &ApiState,
    requested_ids: &[Uuid],
) -> AppResult<Vec<emby_db::models::CollectionRow>> {
    if requested_ids.is_empty() {
        return Ok(Vec::new());
    }

    let collections: HashMap<Uuid, emby_db::models::CollectionRow> =
        emby_db::repo::collections::get_by_ids(&state.db, requested_ids)
            .await?
            .into_iter()
            .map(|collection| (collection.id, collection))
            .collect();
    Ok(requested_ids
        .iter()
        .filter_map(|id| collections.get(id).cloned())
        .collect())
}

pub(super) fn requested_item_positions(
    requested_ids: &[Uuid],
    collections: &[emby_db::models::CollectionRow],
    media_items: &[emby_db::models::MediaItemRow],
) -> HashMap<String, usize> {
    let requested_positions = requested_resource_positions(requested_ids);
    let mut positions = HashMap::new();
    for collection in collections {
        if let Some(position) = requested_positions.get(&collection.id) {
            positions.insert(collection.public_id.to_string(), *position);
        }
    }
    for item in media_items {
        if let Some(position) = requested_positions.get(&item.id) {
            positions.insert(item.public_id.to_string(), *position);
        }
    }
    positions
}

pub(super) fn requested_resource_positions(requested_ids: &[Uuid]) -> HashMap<Uuid, usize> {
    let mut positions = HashMap::with_capacity(requested_ids.len());
    for (position, id) in requested_ids.iter().enumerate() {
        positions.entry(*id).or_insert(position);
    }
    positions
}

pub(super) fn sort_media_rows_by_requested_ids(
    rows: &mut [emby_db::models::MediaItemRow],
    requested_ids: &[Uuid],
) {
    if requested_ids.is_empty() {
        return;
    }
    let positions = requested_resource_positions(requested_ids);
    rows.sort_by_key(|row| positions.get(&row.id).copied().unwrap_or(usize::MAX));
}

pub(super) fn requested_item_positions_with_virtual_entries(
    requested_ids: &[RequestedItemId],
    collections: &[emby_db::models::CollectionRow],
    media_ids: &HashMap<Uuid, String>,
    virtual_items: &[Value],
) -> HashMap<String, usize> {
    let collection_ids: HashMap<Uuid, String> = collections
        .iter()
        .map(|collection| (collection.id, collection.public_id.to_string()))
        .collect();
    let virtual_ids: HashSet<&str> = virtual_items
        .iter()
        .filter_map(|item| item.get("Id").and_then(Value::as_str))
        .collect();
    let mut positions = HashMap::new();
    for (position, requested_id) in requested_ids.iter().enumerate() {
        let public_id = match requested_id {
            RequestedItemId::Resource(id) => collection_ids
                .get(id)
                .or_else(|| media_ids.get(id))
                .map(String::as_str),
            RequestedItemId::VirtualPerson(id) if virtual_ids.contains(id.as_str()) => {
                Some(id.as_str())
            }
            RequestedItemId::VirtualPerson(_) => None,
            RequestedItemId::SystemRoot(root) if virtual_ids.contains(root.id()) => Some(root.id()),
            RequestedItemId::SystemRoot(_) => None,
        };
        if let Some(public_id) = public_id {
            positions.entry(public_id.to_string()).or_insert(position);
        }
    }
    positions
}

pub(super) fn merge_requested_collection_items(
    mut media_items: Vec<Value>,
    mut collections: Vec<Value>,
    positions: &HashMap<String, usize>,
    start_index: i64,
    limit: Option<i64>,
) -> (Vec<Value>, i32) {
    media_items.append(&mut collections);
    media_items.sort_by_key(|item| {
        item.get("Id")
            .and_then(Value::as_str)
            .and_then(|id| positions.get(id))
            .copied()
            .unwrap_or(usize::MAX)
    });
    paginate_projected_items(media_items, start_index, limit)
}

pub(super) fn merge_requested_items_with_virtual_entries(
    mut media_items: Vec<Value>,
    mut collections: Vec<Value>,
    mut virtual_items: Vec<Value>,
    positions: &HashMap<String, usize>,
    start_index: i64,
    limit: Option<i64>,
) -> (Vec<Value>, i32) {
    media_items.append(&mut collections);
    media_items.append(&mut virtual_items);
    media_items.sort_by_key(|item| {
        item.get("Id")
            .and_then(Value::as_str)
            .and_then(|id| positions.get(id))
            .copied()
            .unwrap_or(usize::MAX)
    });
    paginate_projected_items(media_items, start_index, limit)
}

pub(super) fn paginate_projected_items(
    items: Vec<Value>,
    start_index: i64,
    limit: Option<i64>,
) -> (Vec<Value>, i32) {
    let total = items.len() as i32;
    let start = start_index.max(0) as usize;
    let take = limit
        .unwrap_or_else(|| items.len().saturating_sub(start) as i64)
        .max(0) as usize;
    (items.into_iter().skip(start).take(take).collect(), total)
}

/// Extra filter options for BoxSet browsing (`IsFolder`, `ExcludeItemIds`, and
/// alphabetical range filters).
#[derive(Default)]
pub(super) struct BoxSetBrowseFilters<'a> {
    pub is_folder: Option<bool>,
    pub exclude_tokens: &'a [String],
    pub name_starts_with: Option<&'a str>,
    pub name_starts_with_or_greater: Option<&'a str>,
    pub name_less_than: Option<&'a str>,
}

/// Count through the same visibility and favorite filters as BoxSet browsing.
/// A zero limit skips sorting, artwork and DTO projection.
pub(super) async fn visible_collection_count(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    is_favorite: Option<bool>,
    collection_ids: &[Uuid],
) -> AppResult<i32> {
    let (_, total) = collection_box_sets(
        state,
        viewer_user_id,
        is_admin,
        false,
        is_favorite,
        0,
        Some(0),
        &[],
        collection_ids,
        &BoxSetBrowseFilters::default(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn collection_box_sets(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    include_user_data: bool,
    is_favorite: Option<bool>,
    start_index: i64,
    limit: Option<i64>,
    list_item_ids: &[Uuid],
    collection_ids: &[Uuid],
    extra: &BoxSetBrowseFilters<'_>,
    search_term: Option<&str>,
    sort_by: Option<&str>,
    sort_order: Option<&str>,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<(Vec<Value>, i32)> {
    collection_box_sets_with_projection(
        state,
        viewer_user_id,
        is_admin,
        include_user_data,
        is_favorite,
        start_index,
        limit,
        list_item_ids,
        collection_ids,
        extra,
        search_term,
        sort_by,
        sort_order,
        ItemProjection::Browse,
        fields,
        enable_images,
        enable_image_types,
        image_type_limit,
    )
    .await
}

pub(super) async fn collection_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    collection_id: Uuid,
) -> AppResult<Option<Value>> {
    let (collections, _) = collection_box_sets_with_projection(
        state,
        viewer_user_id,
        is_admin,
        true,
        None,
        0,
        None,
        &[],
        &[collection_id],
        &BoxSetBrowseFilters::default(),
        None,
        None,
        None,
        ItemProjection::Detail,
        None,
        None,
        None,
        None,
    )
    .await?;
    Ok(collections.into_iter().next())
}

pub(super) async fn playlist_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    playlist_id: Uuid,
) -> AppResult<Option<Value>> {
    let Some(playlist) = emby_db::repo::playlists::get_by_id(&state.db, playlist_id).await? else {
        return Ok(None);
    };
    if !is_admin && playlist.user_id != viewer_user_id {
        return Ok(None);
    }
    let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
    let child_count = emby_db::repo::playlists::get_visible_item_count(
        &state.db,
        playlist.id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;
    let dto = BaseItemDto {
        id: Some(playlist.public_id.to_string()),
        name: Some(playlist.name.clone()),
        server_id: Some(state.config.server_id.clone()),
        etag: Some(stable_tag(&format!(
            "playlist:{}:{}:{}",
            playlist.id, playlist.created_at, playlist.name
        ))),
        date_created: Some(emby_date(playlist.created_at)),
        date_modified: Some(emby_date(playlist.created_at)),
        sort_name: Some(playlist.name.clone()),
        forced_sort_name: Some(playlist.name),
        media_type: playlist.media_type.or_else(|| Some("Video".into())),
        child_count: Some(child_count as i32),
        can_delete: Some(true),
        can_download: Some(false),
        supports_sync: Some(true),
        display_preferences_id: Some(playlist.public_id.to_string()),
        presentation_unique_key: Some(playlist.public_id.to_string()),
        item_type: Some("Playlist".into()),
        is_folder: Some(true),
        user_data: Some(collection_user_data(false)),
        ..Default::default()
    };
    Ok(Some(project_item_dto_with_image_options(
        dto,
        ItemProjection::Detail,
        None,
        None,
        None,
        None,
    )))
}

pub(super) async fn library_detail_item(
    state: &ApiState,
    viewer_user_id: Uuid,
    library_id: Uuid,
) -> AppResult<Option<Value>> {
    let visible = visible_library_ids(state, viewer_user_id).await?;
    if !visible.contains(&library_id) {
        return Ok(None);
    }
    let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(None);
    };
    let primary_tag = library_primary_image_tags(state, &[library.id])
        .await?
        .remove(&library.id);
    let child_count =
        library_root_child_counts(state, Some(viewer_user_id), std::slice::from_ref(&library))
            .await?
            .remove(&library.id)
            .unwrap_or(0);
    let mut item = crate::routes::library::collection_folder_base_item(
        &state.config.server_id,
        &library,
        primary_tag,
        true,
    );
    if let Some(object) = item.as_object_mut() {
        object.insert("ChildCount".into(), json!(child_count));
    }
    Ok(Some(item))
}

#[allow(clippy::too_many_arguments)]
async fn collection_box_sets_with_projection(
    state: &ApiState,
    viewer_user_id: Uuid,
    is_admin: bool,
    include_user_data: bool,
    is_favorite: Option<bool>,
    start_index: i64,
    limit: Option<i64>,
    list_item_ids: &[Uuid],
    collection_ids: &[Uuid],
    extra: &BoxSetBrowseFilters<'_>,
    search_term: Option<&str>,
    sort_by: Option<&str>,
    sort_order: Option<&str>,
    projection: ItemProjection,
    fields: Option<&str>,
    enable_images: Option<bool>,
    enable_image_types: Option<&str>,
    image_type_limit: Option<i32>,
) -> AppResult<(Vec<Value>, i32)> {
    use emby_db::repo::items::{SortKey, SortSpec};

    if extra.is_folder == Some(false) {
        return Ok((Vec::new(), 0));
    }

    let (enable_chinese_search, enable_pinyin_sort) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.enable_chinese_search,
            rt.enhancements.enable_pinyin_sort,
        )
    };
    let access = crate::routes::access::UserAccessContext::load(state, viewer_user_id).await?;
    let rows = if search_term
        .map(str::trim)
        .is_some_and(|term| !term.is_empty())
    {
        emby_db::repo::collections::list_filtered(&state.db, search_term, enable_chinese_search)
            .await?
    } else if !collection_ids.is_empty() {
        emby_db::repo::collections::get_by_ids(&state.db, collection_ids).await?
    } else {
        emby_db::repo::collections::get_all(&state.db).await?
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|collection| {
            let pub_id_str = collection.public_id.to_string();
            let uuid_str = collection.id.to_string();
            let simple_uuid = collection.id.simple().to_string();
            let not_excluded = extra.exclude_tokens.is_empty()
                || !extra.exclude_tokens.iter().any(|tok| {
                    tok == &pub_id_str
                        || tok.eq_ignore_ascii_case(&uuid_str)
                        || tok.eq_ignore_ascii_case(&simple_uuid)
                });
            let sort_key = if enable_pinyin_sort {
                if !collection.pinyin_sort_name.is_empty() {
                    collection.pinyin_sort_name.clone()
                } else {
                    emby_core::chinese::pinyin_sort_key(&collection.name, None)
                }
            } else {
                collection.name.to_lowercase()
            };
            let matches_starts_with = extra
                .name_starts_with
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none_or(|prefix| sort_key.starts_with(&prefix.to_lowercase()));
            let matches_starts_or_greater = extra
                .name_starts_with_or_greater
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none_or(|bound| sort_key.as_str() >= bound.to_lowercase().as_str());
            let matches_less_than = extra
                .name_less_than
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .is_none_or(|bound| sort_key.as_str() < bound.to_lowercase().as_str());
            not_excluded
                && matches_starts_with
                && matches_starts_or_greater
                && matches_less_than
                && (is_admin
                    || collection.user_id.is_none()
                    || collection.user_id == Some(viewer_user_id))
                && (collection_ids.is_empty() || collection_ids.contains(&collection.id))
        })
        .collect();
    let row_ids: Vec<Uuid> = rows.iter().map(|collection| collection.id).collect();
    let favorite_ids = if include_user_data || is_favorite.is_some() {
        emby_db::repo::collections::favorite_ids(&state.db, viewer_user_id, &row_ids).await?
    } else {
        HashSet::new()
    };
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|collection| {
            is_favorite.is_none_or(|expected| favorite_ids.contains(&collection.id) == expected)
        })
        .collect();
    let row_ids: Vec<Uuid> = rows.iter().map(|collection| collection.id).collect();
    let summaries = collection_browse_summaries(state, &row_ids, &access, list_item_ids).await?;
    rows.retain(|collection| {
        let summary = summaries.get(&collection.id).copied().unwrap_or_default();
        (list_item_ids.is_empty() || summary.contains_requested_item)
            && (is_admin || summary.visible_child_count > 0)
    });
    if limit == Some(0) {
        return Ok((Vec::new(), rows.len() as i32));
    }
    // Precompute sort keys once per collection, reusing persisted
    // `pinyin_sort_name` from PostgreSQL instead of recomputing pinyin inside
    // every comparator invocation.
    let sort_keys: HashMap<Uuid, String> = rows
        .iter()
        .map(|collection| {
            let key = if enable_pinyin_sort {
                if !collection.pinyin_sort_name.is_empty() {
                    collection.pinyin_sort_name.clone()
                } else {
                    emby_core::chinese::pinyin_sort_key(&collection.name, None)
                }
            } else {
                collection.name.to_lowercase()
            };
            (collection.id, key)
        })
        .collect();
    if sort_by.is_some() || sort_order.is_some() || enable_pinyin_sort {
        let sort_spec = SortSpec::parse(sort_by, sort_order);
        rows.sort_by(|left, right| {
            let left_key = sort_keys
                .get(&left.id)
                .map(String::as_str)
                .unwrap_or(left.name.as_str());
            let right_key = sort_keys
                .get(&right.id)
                .map(String::as_str)
                .unwrap_or(right.name.as_str());
            for clause in &sort_spec.clauses {
                let desc = clause.direction.is_descending();
                let ord = match clause.key {
                    SortKey::DateCreated | SortKey::DateLastContentAdded => {
                        if desc {
                            right.created_at.cmp(&left.created_at)
                        } else {
                            left.created_at.cmp(&right.created_at)
                        }
                    }
                    SortKey::DateModified => {
                        if desc {
                            right.date_modified.cmp(&left.date_modified)
                        } else {
                            left.date_modified.cmp(&right.date_modified)
                        }
                    }
                    SortKey::IsFavoriteOrLiked => {
                        let l = favorite_ids.contains(&left.id);
                        let r = favorite_ids.contains(&right.id);
                        if desc { r.cmp(&l) } else { l.cmp(&r) }
                    }
                    _ => {
                        let ord = left_key.cmp(right_key);
                        if desc { ord.reverse() } else { ord }
                    }
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            let ord = left_key.cmp(right_key);
            if sort_spec.primary_direction.is_descending() {
                ord.reverse()
            } else {
                ord
            }
        });
    }
    let row_ids: Vec<Uuid> = rows.iter().map(|collection| collection.id).collect();
    let image_tags = collection_image_tags_for_ids(state, &row_ids).await?;
    let mut items = Vec::new();
    for collection in rows {
        let summary = summaries.get(&collection.id).copied().unwrap_or_default();
        let (image_tags, backdrop_tags) = image_tags
            .get(&collection.id)
            .cloned()
            .unwrap_or_else(|| (Value::Object(Map::new()), Value::Array(Vec::new())));
        let collection_name = collection.name.clone();
        let collection_etag = collection_etag(&collection);
        let external_urls = collection_external_urls(&collection);
        let image_tags: HashMap<String, String> =
            serde_json::from_value(image_tags).unwrap_or_default();
        let backdrop_image_tags: Vec<String> =
            serde_json::from_value(backdrop_tags).unwrap_or_default();
        let has_primary_image = image_tags.contains_key("Primary");
        let mut item = BaseItemDto {
            id: Some(collection.public_id.to_string()),
            name: Some(collection_name.clone()),
            server_id: Some(state.config.server_id.clone()),
            etag: Some(collection_etag),
            date_created: Some(emby_date(collection.created_at)),
            date_modified: Some(emby_date(collection.date_modified)),
            can_delete: Some(is_admin || collection.user_id == Some(viewer_user_id)),
            can_download: Some(false),
            supports_sync: Some(true),
            display_order: Some("PremiereDate".into()),
            display_preferences_id: Some(viewer_user_id.to_string()),
            forced_sort_name: Some(collection_name.clone()),
            sort_name: Some(collection_name),
            overview: collection.overview.filter(|value| !value.trim().is_empty()),
            child_count: Some(summary.visible_child_count.try_into().unwrap_or(i32::MAX)),
            lock_data: Some(collection.is_locked),
            presentation_unique_key: Some(collection.public_id.to_string()),
            provider_ids: serde_json::from_value(collection.provider_ids).ok(),
            image_tags,
            backdrop_image_tags,
            primary_image_aspect_ratio: has_primary_image.then_some(2.0 / 3.0),
            external_urls: serde_json::from_value(Value::Array(external_urls)).unwrap_or_default(),
            item_type: Some("BoxSet".into()),
            is_folder: Some(true),
            ..Default::default()
        };
        if include_user_data {
            item.user_data = Some(collection_user_data(favorite_ids.contains(&collection.id)));
        }
        let mut item = project_item_dto_with_image_options(
            item,
            projection,
            fields,
            enable_images,
            enable_image_types,
            image_type_limit,
        );
        if matches!(projection, ItemProjection::Browse)
            && let Some(object) = item.as_object_mut()
        {
            // Box sets do not expose the generic folder count in Emby's
            // browse projection, and an unlocked collection omits LockData.
            object.remove("ChildCount");
            if !collection.is_locked {
                object.remove("LockData");
            }
        }
        items.push(item);
    }
    Ok(paginate_projected_items(items, start_index, limit))
}

pub(super) type CollectionBrowseSummary = emby_db::repo::collections::CollectionBrowseSummary;

pub(super) async fn collection_browse_summaries(
    state: &ApiState,
    collection_ids: &[Uuid],
    access: &crate::routes::access::UserAccessContext,
    requested_item_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, CollectionBrowseSummary>> {
    let rows = emby_db::repo::collections::get_browse_summaries(
        &state.db,
        collection_ids,
        &access.visible_library_ids,
        requested_item_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.collection_id, row))
        .collect())
}

pub(super) async fn collection_image_tags_for_ids(
    state: &ApiState,
    collection_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, (Value, Value)>> {
    let rows =
        emby_db::repo::images::list_owner_image_tags(&state.db, "Collection", collection_ids)
            .await?;
    let mut tags: HashMap<Uuid, (Map<String, Value>, Vec<Value>)> = HashMap::new();
    for (collection_id, image_type, tag) in rows {
        let (image_tags, backdrop_tags) = tags.entry(collection_id).or_default();
        if image_type.eq_ignore_ascii_case("Backdrop") {
            backdrop_tags.push(Value::String(tag));
        } else {
            image_tags.entry(image_type).or_insert(Value::String(tag));
        }
    }
    Ok(tags
        .into_iter()
        .map(|(id, (image_tags, backdrop_tags))| {
            (id, (Value::Object(image_tags), Value::Array(backdrop_tags)))
        })
        .collect())
}

pub(super) fn collection_etag(collection: &emby_db::models::CollectionRow) -> String {
    stable_tag(&format!(
        "{}:{}:{}:{}",
        collection.id, collection.date_modified, collection.name, collection.provider_ids
    ))
}

pub(super) fn collection_external_urls(collection: &emby_db::models::CollectionRow) -> Vec<Value> {
    collection
        .provider_ids
        .get("Tmdb")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| {
            vec![json!({
                "Name": "TheMovieDb",
                "Url": format!("https://www.themoviedb.org/collection/{id}"),
            })]
        })
        .unwrap_or_default()
}

pub(super) async fn collection_child_items(
    state: &ApiState,
    collection: emby_db::models::CollectionRow,
    viewer_user_id: Uuid,
    is_admin: bool,
    q: &ItemsQuery,
    mut query: ItemQuery,
) -> AppResult<(Vec<Value>, i32)> {
    let collection_id = collection.id;
    if !is_admin && collection.user_id.is_some() && collection.user_id != Some(viewer_user_id) {
        return Err(AppError::NotFound(format!(
            "Item {collection_id} not found"
        )));
    }
    query.collection_id = Some(collection_id);
    query.user_id = Some(viewer_user_id);
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let items = rows_to_list_dtos_off_thread(
        state,
        result.items,
        Some(state.config.server_id.as_str()),
        ItemProjection::Browse,
        q.fields.as_deref(),
    )
    .await?;
    let items = finalize_item_list(
        state,
        items,
        viewer_user_id,
        ItemListOptions {
            projection: ItemProjection::Browse,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: true,
        },
    )
    .await?;
    Ok((items, result.total_count as i32))
}

pub async fn next_up_episode_rows(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[Uuid],
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    series_id: Uuid,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    // Emby only populates this feed for an explicitly selected series. It starts
    // after the most recently played regular episode; timestamps rounded to the
    // same second fall back to the earlier episode in series order.
    emby_db::repo::items::get_next_up_for_series(
        &state.db,
        user_id,
        series_id,
        visible_library_ids,
        tag_policy.map(|policy| policy.tags.as_slice()),
        tag_policy.is_some_and(|policy| policy.inclusive),
        rating_limit,
        start_index,
        limit,
    )
    .await
}

/// Builds Emby's global Next Up fallback. A nonempty `SeriesId` that does not
/// resolve to a Series switches the server into this mode, where each watched
/// show contributes only the episode following its most recently played one.
pub async fn next_up_global_episode_rows(
    state: &ApiState,
    user_id: Uuid,
    visible_library_ids: &[Uuid],
    tag_policy: Option<&crate::routes::access::TagVisibilityPolicy>,
    rating_limit: Option<i32>,
    start_index: i64,
    limit: i64,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    emby_db::repo::items::get_next_up_global(
        &state.db,
        user_id,
        visible_library_ids,
        tag_policy.map(|policy| policy.tags.as_slice()),
        tag_policy.is_some_and(|policy| policy.inclusive),
        rating_limit,
        start_index,
        limit,
    )
    .await
}

// ── 用户根目录 ────────────────────────────────────────────────

pub(super) async fn get_user_root(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }

    Ok(Json(user_root_item_value(&state, user_id).await?))
}

pub(super) async fn root_library_summary(
    state: &ApiState,
    user_id: Uuid,
) -> AppResult<(usize, String)> {
    let allowed: HashSet<Uuid> = visible_library_ids(&state, user_id)
        .await?
        .into_iter()
        .collect();
    let mut libs = emby_db::repo::libraries::get_all(&state.db).await?;
    libs.retain(|library| allowed.contains(&library.id));
    let date_created = libs
        .iter()
        .map(|lib| lib.created_at)
        .min()
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%S.0000000Z")
        .to_string();

    Ok((libs.len(), date_created))
}

pub(super) async fn user_root_item_value(state: &ApiState, user_id: Uuid) -> AppResult<Value> {
    let (child_count, date_created) = root_library_summary(state, user_id).await?;

    Ok(json!({
        "Name": "Media Folders",
        "ServerId": state.config.server_id,
        "Id": "2",
        "Etag": stable_tag("root:etag"),
        "DateCreated": date_created,
        "DateModified": "0001-01-01T00:00:00.0000000Z",
        "CanDelete": false,
        "CanDownload": false,
        "PresentationUniqueKey": stable_tag("root:presentation"),
        "SortName": "Media Folders",
        "ForcedSortName": "Media Folders",
        "ExternalUrls": [],
        "Taglines": [],
        "RemoteTrailers": [],
        "ProviderIds": {},
        "IsFolder": true,
        "Type": "UserRootFolder",
        "UserData": {
            "PlaybackPositionTicks": 0,
            "IsFavorite": false,
            "Played": false,
        },
        "ChildCount": child_count,
        "DisplayPreferencesId": stable_tag("root:display"),
        "ImageTags": {},
        "BackdropImageTags": [],
        "LockedFields": [],
        "LockData": false,
    }))
}

pub(super) async fn aggregate_root_item_value(state: &ApiState, user_id: Uuid) -> AppResult<Value> {
    let (child_count, date_created) = root_library_summary(state, user_id).await?;

    Ok(json!({
        "Name": "root",
        "ServerId": state.config.server_id,
        "Id": "1",
        "Etag": stable_tag("root:etag"),
        "DateCreated": date_created,
        "DateModified": "0001-01-01T00:00:00.0000000Z",
        "CanDelete": false,
        "CanDownload": false,
        "PresentationUniqueKey": stable_tag("aggregate-root:presentation"),
        "SortName": "root",
        "ForcedSortName": "root",
        "ExternalUrls": [],
        "Taglines": [],
        "RemoteTrailers": [],
        "ProviderIds": {},
        "IsFolder": true,
        "Type": "AggregateFolder",
        "UserData": {
            "PlaybackPositionTicks": 0,
            "IsFavorite": false,
            "Played": false,
        },
        "ChildCount": child_count,
        "DisplayPreferencesId": stable_tag("aggregate-root:display"),
        "ImageTags": {},
        "BackdropImageTags": [],
        "LockedFields": [],
        "LockData": false,
    }))
}
