//! Item listing, search hints, counts, prefixes, Latest, Resume, item detail, and misc item reads.

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, OriginalUri, Path, Query, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use emby_core::{
    error::{AppError, AppResult},
    state::MediaResourceKind,
};
use emby_db::repo::items::ItemQuery;
use emby_dto::{base_item::BaseItemDto, query::ItemCounts};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

use super::dto::{
    ITEM_DETAIL_USER_CACHE_TTL, attach_user_data_to_detail_payload, item_detail_payload,
    local_user_item_detail_cache_key, row_to_dto_with_server_id, rows_to_list_dtos_off_thread,
    rows_to_list_dtos_with_server_id, user_item_detail_cache_key,
};
use super::hierarchy::{
    aggregate_root_item_value, apply_parent_or_library_filter, apply_root_library_browse_type,
    attach_folder_runtime_ticks, attach_tv_folder_counts, attach_tv_folder_metadata_for_projection,
    collection_box_sets, collection_child_items, collection_detail_item,
    collection_type_is_allowed, collections_requested_by_id, is_box_set_only_request,
    is_playlist_only_request, is_root_items_request, is_user_root_items_request,
    library_detail_item, merge_requested_collection_items,
    merge_requested_items_with_virtual_entries, playlist_detail_item, playlist_folder_items,
    requested_item_positions, requested_item_positions_with_virtual_entries, root_browse_mode,
    root_items_response, selected_system_root_items, sort_media_rows_by_requested_ids,
    user_root_item_value,
};
use super::people::{
    apply_person_filters, can_page_virtual_people_in_database, find_person_item_dto_for_user,
    project_person_rows_with_user_data, projected_people_for_mixed_items,
    projected_people_page_for_mixed_items, projected_requested_virtual_people,
    remove_person_aspect_ratio, remove_series_runtime_ticks, requested_item_types_are_only_person,
    requested_item_types_exclude_person, should_include_people_in_mixed_items,
    should_include_requested_virtual_people, sort_projected_items, stable_numeric_id,
};
use super::projection::{
    ItemProjection, project_item_dto_with_image_options, project_items_with_image_options,
};
use super::user_data::{
    apply_user_download_policy_to_items, attach_user_data, attach_user_data_to_items,
};
use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::{
    resolve_media_resource_ids_cached, resolve_optional_parent_id,
};
use crate::routes::access::{
    apply_tag_visibility_policy, item_if_accessible, parental_rating_limit,
    parse_emby_path_user_id, parse_emby_query_user_id, policy_denied_user_name,
    require_item_access, visible_library_ids,
};
use crate::state::ApiState;

#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ItemsQuery {
    #[serde(alias = "userId", alias = "userid", alias = "UserID")]
    pub(super) user_id: Option<String>,
    #[serde(alias = "parentId", alias = "parentid", alias = "ParentID")]
    pub(super) parent_id: Option<String>,
    #[serde(alias = "includeItemTypes", alias = "includeitemtypes")]
    pub(super) include_item_types: Option<String>,
    #[serde(alias = "excludeItemTypes", alias = "excludeitemtypes")]
    pub(super) exclude_item_types: Option<String>,
    #[serde(alias = "recursive")]
    pub(super) recursive: Option<bool>,
    #[serde(alias = "sortBy", alias = "sortby")]
    pub(super) sort_by: Option<String>,
    #[serde(alias = "sortOrder", alias = "sortorder")]
    pub(super) sort_order: Option<String>,
    #[serde(alias = "startIndex", alias = "startindex")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(super) start_index: Option<i64>,
    #[serde(alias = "limit")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(super) limit: Option<i64>,
    #[serde(alias = "filters")]
    pub(super) filters: Option<String>,
    #[serde(alias = "searchTerm", alias = "searchterm")]
    pub(super) search_term: Option<String>,
    #[serde(alias = "fields")]
    pub(super) fields: Option<String>,
    #[serde(alias = "enableImages", alias = "enableimages")]
    pub(super) enable_images: Option<bool>,
    #[serde(alias = "enableImageTypes", alias = "enableimagetypes")]
    pub(super) enable_image_types: Option<String>,
    #[serde(alias = "imageTypeLimit", alias = "imagetypelimit")]
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) image_type_limit: Option<i32>,
    #[serde(alias = "enableUserData", alias = "enableuserdata")]
    pub(super) enable_user_data: Option<bool>,
    #[serde(alias = "enableTotalRecordCount", alias = "enabletotalrecordcount")]
    pub(super) enable_total_record_count: Option<bool>,
    #[serde(rename = "Ids", alias = "ids", alias = "IDs")]
    pub(super) ids: Option<String>,
    #[serde(alias = "excludeItemIds", alias = "excludeitemids")]
    pub(super) exclude_item_ids: Option<String>,
    #[serde(rename = "ListItemIds", alias = "listItemIds", alias = "list_item_ids")]
    pub(super) list_item_ids: Option<String>,
    #[serde(alias = "mediaTypes", alias = "mediatypes")]
    pub(super) media_types: Option<String>,
    #[serde(alias = "nameStartsWith", alias = "namestartswith")]
    pub(super) name_starts_with: Option<String>,
    #[serde(alias = "nameStartsWithOrGreater", alias = "namestartswithorgreater")]
    pub(super) name_starts_with_or_greater: Option<String>,
    #[serde(alias = "nameLessThan", alias = "namelessthan")]
    pub(super) name_less_than: Option<String>,
    #[serde(alias = "minPremiereDate", alias = "minpremieredate")]
    pub(super) min_premiere_date: Option<String>,
    #[serde(alias = "maxPremiereDate", alias = "maxpremieredate")]
    pub(super) max_premiere_date: Option<String>,
    #[serde(alias = "parentIndexNumber", alias = "parentindexnumber")]
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) parent_index_number: Option<i32>,
    #[serde(alias = "minCommunityRating", alias = "mincommunityrating")]
    pub(super) min_community_rating: Option<f32>,
    #[serde(alias = "officialRatings", alias = "officialratings")]
    pub(super) official_ratings: Option<String>,
    #[serde(alias = "videoCodecs", alias = "videocodecs")]
    pub(super) video_codecs: Option<String>,
    #[serde(alias = "audioCodecs", alias = "audiocodecs")]
    pub(super) audio_codecs: Option<String>,
    #[serde(alias = "subtitleCodecs", alias = "subtitlecodecs")]
    pub(super) subtitle_codecs: Option<String>,
    #[serde(alias = "containers")]
    pub(super) containers: Option<String>,
    #[serde(alias = "isPlayed", alias = "isplayed")]
    pub(super) is_played: Option<bool>,
    #[serde(alias = "isFavorite", alias = "isfavorite")]
    pub(super) is_favorite: Option<bool>,
    #[serde(alias = "isFolder", alias = "isfolder")]
    pub(super) is_folder: Option<bool>,
    #[serde(alias = "hasThemeSong", alias = "hasthemesong")]
    pub(super) has_theme_song: Option<bool>,
    #[serde(alias = "hasThemeVideo", alias = "hasthemevideo")]
    pub(super) has_theme_video: Option<bool>,
    #[serde(alias = "hasSpecialFeature", alias = "hasspecialfeature")]
    pub(super) has_special_feature: Option<bool>,
    #[serde(alias = "hasTrailer", alias = "hastrailer")]
    pub(super) has_trailer: Option<bool>,
    #[serde(alias = "isMovie", alias = "ismovie")]
    pub(super) is_movie: Option<bool>,
    #[serde(alias = "isSeries", alias = "isseries")]
    pub(super) is_series: Option<bool>,
    #[serde(alias = "isNews", alias = "isnews")]
    pub(super) is_news: Option<bool>,
    #[serde(alias = "isKids", alias = "iskids")]
    pub(super) is_kids: Option<bool>,
    #[serde(alias = "isSports", alias = "issports")]
    pub(super) is_sports: Option<bool>,
    #[serde(alias = "isNew", alias = "isnew")]
    pub(super) is_new: Option<bool>,
    #[serde(alias = "isPremiere", alias = "ispremiere")]
    pub(super) is_premiere: Option<bool>,
    #[serde(alias = "isNewOrPremiere", alias = "isneworpremiere")]
    pub(super) is_new_or_premiere: Option<bool>,
    #[serde(alias = "isRepeat", alias = "isrepeat")]
    pub(super) is_repeat: Option<bool>,
    #[serde(rename = "Is3D", alias = "is3D", alias = "is3d")]
    pub(super) is_3d: Option<bool>,
    #[serde(rename = "IsHD", alias = "isHd", alias = "ishd")]
    pub(super) is_hd: Option<bool>,
    #[serde(rename = "Is4K", alias = "is4K", alias = "is4k")]
    pub(super) is_4k: Option<bool>,
    #[serde(alias = "isLocked", alias = "islocked")]
    pub(super) is_locked: Option<bool>,
    #[serde(alias = "hasSubtitles", alias = "hassubtitles")]
    pub(super) has_subtitles: Option<bool>,
    #[serde(alias = "anyProviderIdEquals", alias = "anyprovideridequals")]
    pub(super) any_provider_id_equals: Option<String>,
    #[serde(alias = "years")]
    pub(super) years: Option<String>,
    #[serde(alias = "hasTmdbId", alias = "hastmdbid")]
    pub(super) has_tmdb_id: Option<bool>,
    #[serde(alias = "hasTvdbId", alias = "hastvdbid")]
    pub(super) has_tvdb_id: Option<bool>,
    #[serde(alias = "hasImdbId", alias = "hasimdbid")]
    pub(super) has_imdb_id: Option<bool>,
    #[serde(alias = "hasOverview", alias = "hasoverview")]
    pub(super) has_overview: Option<bool>,
    #[serde(alias = "hasOfficialRating", alias = "hasofficialrating")]
    pub(super) has_official_rating: Option<bool>,
    #[serde(alias = "hasParentalRating", alias = "hasparentalrating")]
    pub(super) has_parental_rating: Option<bool>,
    #[serde(alias = "isSpecialSeason", alias = "isspecialseason")]
    pub(super) is_special_season: Option<bool>,
    #[serde(alias = "isUnaired", alias = "isunaired")]
    pub(super) is_unaired: Option<bool>,
    #[serde(alias = "libraryId", alias = "libraryid", alias = "LibraryID")]
    pub(super) library_id: Option<String>,
    #[serde(alias = "personIds", alias = "personids", alias = "PersonIDs")]
    pub(super) person_ids: Option<String>,
    #[serde(alias = "Person", alias = "person", alias = "persons")]
    pub(super) persons: Option<String>,
    #[serde(alias = "personTypes", alias = "persontypes")]
    pub(super) person_types: Option<String>,
    #[serde(alias = "Genres", alias = "genres")]
    pub(super) genres: Option<String>,
    #[serde(alias = "genreIds", alias = "genreids")]
    pub(super) genre_ids: Option<String>,
    #[serde(alias = "Studios", alias = "studios")]
    pub(super) studios: Option<String>,
    #[serde(alias = "studioIds", alias = "studioids")]
    pub(super) studio_ids: Option<String>,
    #[serde(alias = "tags")]
    pub(super) tags: Option<String>,
    #[serde(alias = "excludeTags", alias = "excludetags")]
    pub(super) exclude_tags: Option<String>,
}

pub(super) fn total_record_count(query: &ItemsQuery, total: i32) -> i32 {
    if query.enable_total_record_count == Some(false) {
        0
    } else {
        total
    }
}

pub(super) fn paged_total_record_count(
    query: &ItemsQuery,
    total: i32,
    returned_items: usize,
) -> i32 {
    crate::query::emby_paged_total_record_count(
        query.enable_total_record_count,
        query.start_index,
        query.limit,
        total,
        returned_items,
    )
}

pub(super) fn root_total_record_count(
    query: &ItemsQuery,
    total: i32,
    returned_items: usize,
    is_user_context: bool,
) -> i32 {
    // Emby's Folder-shaped global/aggregate roots use the normal empty-page
    // rule. CollectionFolder-shaped user roots retain their total even when
    // StartIndex is past the final library.
    if is_user_context {
        total_record_count(query, total)
    } else {
        paged_total_record_count(query, total, returned_items)
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ItemCountsQuery {
    #[serde(alias = "userId", alias = "userid", alias = "UserID")]
    pub(super) user_id: Option<String>,
    #[serde(alias = "isFavorite", alias = "isfavorite")]
    pub(super) is_favorite: Option<bool>,
}

pub(super) fn csv_values(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Emby compares tag values case-insensitively but preserves leading and
/// trailing whitespace. Do not reuse the general CSV parser here: it trims
/// values intended for identifier and genre filters.
pub(super) fn csv_tag_values(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn parse_item_years(value: Option<&str>) -> AppResult<Option<Vec<i32>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let mut years = Vec::new();
    for raw in value
        .split(',')
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        let year = raw.parse::<i32>().map_err(|error| {
            let message = match error.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    "Value was either too large or too small for an Int32.".into()
                }
                _ => format!("The input string '{raw}' was not in a correct format."),
            };
            AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message,
            }
        })?;
        years.push(year);
    }
    Ok(Some(years))
}

pub(super) fn parse_any_provider_id_equals(value: Option<&str>) -> Option<Vec<(String, String)>> {
    value.map(|value| {
        value
            .split(',')
            .filter_map(|raw| {
                let (provider_name, provider_id) = raw.trim().split_once('.')?;
                let provider_name = provider_name.trim();
                let provider_id = provider_id.trim();
                (!provider_name.is_empty() && !provider_id.is_empty())
                    .then(|| (provider_name.to_string(), provider_id.to_string()))
            })
            .collect()
    })
}

pub(super) fn provider_id_presence_filters(query: &ItemsQuery) -> Vec<(String, bool)> {
    [
        ("Tmdb", query.has_tmdb_id),
        ("Tvdb", query.has_tvdb_id),
        ("Imdb", query.has_imdb_id),
    ]
    .into_iter()
    .filter_map(|(provider_name, expected)| {
        expected.map(|expected| (provider_name.into(), expected))
    })
    .collect()
}

pub(super) fn parse_emby_date_bound(
    value: Option<&str>,
    end_of_day: bool,
) -> AppResult<Option<chrono::DateTime<chrono::Utc>>> {
    let Some(raw) = value.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(Some(parsed.with_timezone(&chrono::Utc)));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return Ok(Some(naive.and_utc()));
        }
    }
    for fmt in ["%Y-%m-%d", "%Y%m%d"] {
        if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, fmt) {
            let naive = if end_of_day {
                date.and_hms_micro_opt(23, 59, 59, 999_999)
            } else {
                date.and_hms_opt(0, 0, 0)
            }
            .expect("valid calendar date boundary");
            return Ok(Some(naive.and_utc()));
        }
    }
    Err(AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("String '{raw}' was not recognized as a valid DateTime."),
    })
}

pub(super) fn apply_metadata_item_filters(
    query: &ItemsQuery,
    item_query: &mut ItemQuery,
) -> AppResult<()> {
    item_query.production_years = parse_item_years(query.years.as_deref())?;
    item_query.any_provider_id_equals =
        parse_any_provider_id_equals(query.any_provider_id_equals.as_deref());
    item_query.provider_id_presence = provider_id_presence_filters(query);
    item_query.has_overview = query.has_overview;
    item_query.has_official_rating = query.has_official_rating;
    item_query.has_parental_rating = query.has_parental_rating;
    item_query.is_special_season = query.is_special_season;
    item_query.is_unaired = query.is_unaired;
    item_query.is_hd = query.is_hd;
    item_query.is_4k = query.is_4k;
    item_query.is_locked = query.is_locked;
    item_query.has_subtitles = query.has_subtitles;
    item_query.min_community_rating = query.min_community_rating;
    item_query.parent_index_number = query.parent_index_number;
    item_query.min_premiere_date =
        parse_emby_date_bound(query.min_premiere_date.as_deref(), false)?;
    item_query.max_premiere_date = parse_emby_date_bound(query.max_premiere_date.as_deref(), true)?;
    item_query.name_starts_with = query
        .name_starts_with
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    item_query.name_starts_with_or_greater = query
        .name_starts_with_or_greater
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    item_query.name_less_than = query
        .name_less_than
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let official_ratings = csv_or_pipe_values(query.official_ratings.as_deref());
    if !official_ratings.is_empty() {
        item_query.official_ratings = Some(official_ratings);
    }
    let video_codecs = csv_values(query.video_codecs.as_deref());
    if !video_codecs.is_empty() {
        item_query.video_codecs = Some(video_codecs);
    }
    let audio_codecs = csv_values(query.audio_codecs.as_deref());
    if !audio_codecs.is_empty() {
        item_query.audio_codecs = Some(audio_codecs);
    }
    let subtitle_codecs = csv_values(query.subtitle_codecs.as_deref());
    if !subtitle_codecs.is_empty() {
        item_query.subtitle_codecs = Some(subtitle_codecs);
    }
    let containers = csv_values(query.containers.as_deref());
    if !containers.is_empty() {
        item_query.containers = Some(containers);
    }

    // These ItemsService flags are independent nullable state fields, not
    // aliases for DTO Type. The reference Emby returns no rows for either
    // value of a missing nullable field (IsMovie, IsSeries, etc.), whereas
    // absent capability flags behave as false (HasTrailer, Is3D, etc.).
    // Linger currently persists none of these optional capabilities, so
    // preserve the observed distinction rather than silently ignoring them.
    let nullable_state_requested = [
        query.is_movie,
        query.is_series,
        query.is_news,
        query.is_kids,
        query.is_sports,
        query.is_new,
        query.is_premiere,
        query.is_new_or_premiere,
        query.is_repeat,
    ]
    .into_iter()
    .any(|value| value.is_some());
    let missing_capability_required = [
        query.has_theme_song,
        query.has_theme_video,
        query.has_special_feature,
        query.has_trailer,
        query.is_3d,
    ]
    .into_iter()
    .any(|expected| expected == Some(true));
    item_query.force_empty = nullable_state_requested || missing_capability_required;
    Ok(())
}

pub(super) fn has_item_filter(filters: Option<&str>, needle: &str) -> bool {
    csv_values(filters)
        .iter()
        .any(|filter| filter.eq_ignore_ascii_case(needle))
}

pub(super) fn requested_is_favorite(q: &ItemsQuery) -> Option<bool> {
    q.is_favorite
        .or_else(|| has_item_filter(q.filters.as_deref(), "IsFavorite").then_some(true))
}

pub(super) fn requested_is_resumable(q: &ItemsQuery) -> Option<bool> {
    has_item_filter(q.filters.as_deref(), "IsResumable").then_some(true)
}

fn csv_or_pipe_values(value: Option<&str>) -> Vec<String> {
    let raw = value.unwrap_or_default();
    let delimiter = if raw.contains('|') { '|' } else { ',' };
    raw.split(delimiter)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn resolve_media_types_item_types(media_types: Option<&str>) -> Option<Vec<String>> {
    let requested = csv_values(media_types);
    if requested.is_empty() {
        return None;
    }
    let wants_video = requested.iter().any(|mt| mt.eq_ignore_ascii_case("Video"));
    if wants_video {
        Some(vec![
            "Movie".into(),
            "Episode".into(),
            "Video".into(),
            "Trailer".into(),
        ])
    } else {
        Some(Vec::new())
    }
}

/// Shared filter application for both `/Items` and `/Users/{user_id}/Items`.
/// Centralizes type, person, genre/GenreIds, studio/StudioIds, tag, media-type,
/// and ExcludeItemIds filtering so the two routes never drift apart.
async fn apply_shared_items_query_filters(
    state: &ApiState,
    q: &ItemsQuery,
    query: &mut ItemQuery,
    visible_libraries: &[Uuid],
) -> AppResult<()> {
    let mut include_types: Vec<String> = q
        .include_item_types
        .as_deref()
        .map(|types| {
            types
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if let Some(media_type_items) = resolve_media_types_item_types(q.media_types.as_deref()) {
        if media_type_items.is_empty() {
            query.force_empty = true;
        } else if include_types.is_empty() {
            include_types = media_type_items;
        } else {
            include_types.retain(|item_type| {
                media_type_items
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(item_type))
            });
            if include_types.is_empty() {
                query.force_empty = true;
            }
        }
    }

    if include_types.len() == 1 {
        query.item_type = include_types.into_iter().next();
    } else if !include_types.is_empty() {
        query.item_types = Some(include_types);
    }

    if let Some(types) = q.exclude_item_types.as_deref() {
        let type_list: Vec<String> = types
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !type_list.is_empty() {
            query.exclude_item_types = Some(type_list);
        }
    }

    let exclude_tokens = csv_values(q.exclude_item_ids.as_deref());
    if !exclude_tokens.is_empty() {
        let refs: Vec<&str> = exclude_tokens.iter().map(String::as_str).collect();
        let resolved: Vec<Uuid> = resolve_media_resource_ids_cached(&state.inner, &refs)
            .await?
            .into_iter()
            .flatten()
            .collect();
        if !resolved.is_empty() {
            query.exclude_ids = Some(resolved);
        }
    }

    apply_person_filters(
        state,
        query,
        q.person_ids.as_deref(),
        q.persons.as_deref(),
        q.person_types.as_deref(),
    )
    .await?;

    let mut genres = csv_or_pipe_values(q.genres.as_deref());
    let genre_id_tokens = csv_or_pipe_values(q.genre_ids.as_deref());
    if !genre_id_tokens.is_empty() {
        let parsed_uuids: Vec<Uuid> = genre_id_tokens
            .iter()
            .filter_map(|token| Uuid::parse_str(token).ok())
            .collect();
        let mut resolved_names =
            emby_db::repo::taxonomy::get_genre_names_by_ids(&state.db, &parsed_uuids).await?;
        let numeric_ids: Vec<i64> = genre_id_tokens
            .iter()
            .filter_map(|token| token.parse::<i64>().ok())
            .collect();
        if !numeric_ids.is_empty() {
            let all_genres = emby_db::repo::taxonomy::list_values(
                &state.db,
                emby_db::repo::taxonomy::TaxonomyKind::Genres,
                &["Movie", "Series", "Season", "Episode", "Video", "Trailer"],
                visible_libraries,
                None,
                None,
                true,
            )
            .await?;
            for name in all_genres {
                let numeric = stable_numeric_id(&format!("genre:{name}"));
                if numeric_ids.contains(&numeric) && !resolved_names.contains(&name) {
                    resolved_names.push(name);
                }
            }
        }
        if resolved_names.is_empty() && genres.is_empty() {
            query.force_empty = true;
        } else {
            genres.extend(resolved_names);
        }
    }
    if !genres.is_empty() {
        query.genres = Some(genres);
    }

    let mut studios = csv_or_pipe_values(q.studios.as_deref());
    let studio_id_tokens = csv_or_pipe_values(q.studio_ids.as_deref());
    if !studio_id_tokens.is_empty() {
        let all_studios = emby_db::repo::taxonomy::list_values(
            &state.db,
            emby_db::repo::taxonomy::TaxonomyKind::Studios,
            &["Movie", "Series", "Season", "Episode", "Video", "Trailer"],
            visible_libraries,
            None,
            None,
            true,
        )
        .await?;
        let resolved_studios: Vec<String> = all_studios
            .into_iter()
            .filter(|name| {
                let hex_id = crate::routes::taxonomy::taxonomy_id("Studio", name);
                let numeric_id = stable_numeric_id(&format!("studio:{name}")).to_string();
                studio_id_tokens
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(&hex_id) || wanted == &numeric_id)
            })
            .collect();
        if resolved_studios.is_empty() && studios.is_empty() {
            query.force_empty = true;
        } else {
            studios.extend(resolved_studios);
        }
    }
    if !studios.is_empty() {
        query.studios = Some(studios);
    }

    let tags = csv_tag_values(q.tags.as_deref());
    if !tags.is_empty() {
        query.tags = Some(tags);
    }
    let exclude_tags = csv_tag_values(q.exclude_tags.as_deref());
    if !exclude_tags.is_empty() {
        query.exclude_tags = Some(exclude_tags);
    }
    Ok(())
}

pub(super) fn requested_is_played(q: &ItemsQuery) -> Option<bool> {
    q.is_played.or_else(|| {
        if has_item_filter(q.filters.as_deref(), "IsPlayed") {
            Some(true)
        } else if has_item_filter(q.filters.as_deref(), "IsUnplayed") {
            Some(false)
        } else {
            None
        }
    })
}

pub(super) fn requested_is_folder(q: &ItemsQuery) -> Option<bool> {
    q.is_folder.or_else(|| {
        if has_item_filter(q.filters.as_deref(), "IsFolder") {
            Some(true)
        } else if has_item_filter(q.filters.as_deref(), "IsNotFolder") {
            Some(false)
        } else {
            None
        }
    })
}

pub(super) fn csv_uuids(value: Option<&str>) -> AppResult<Vec<Uuid>> {
    csv_values(value)
        .into_iter()
        .map(|id| {
            Uuid::parse_str(&id)
                .map_err(|_| AppError::ValidationError(format!("Invalid item ID: {id}")))
        })
        .collect()
}

#[derive(Clone, Debug)]
pub(super) enum RequestedItemId {
    Resource(Uuid),
    VirtualPerson(String),
    SystemRoot(SystemRootItem),
}

/// Emby owns these two generic `/Items?Ids=` results independently of any
/// persisted library or media entry. The user-scoped list route deliberately
/// does not return them; only the unscoped item query projects them here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SystemRootItem {
    Aggregate,
    User,
}

impl SystemRootItem {
    pub(super) fn from_id(value: &str) -> Option<Self> {
        match value {
            "1" => Some(Self::Aggregate),
            "2" => Some(Self::User),
            _ => None,
        }
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Aggregate => "1",
            Self::User => "2",
        }
    }

    pub(super) fn item_type(self) -> &'static str {
        match self {
            Self::Aggregate => "AggregateFolder",
            Self::User => "UserRootFolder",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Aggregate => "root",
            Self::User => "Media Folders",
        }
    }
}

#[derive(Default)]
pub(super) struct RequestedItemIds {
    pub(super) entries: Vec<RequestedItemId>,
    pub(super) resources: Vec<Uuid>,
}

impl RequestedItemIds {
    pub(super) fn has_virtual_people(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, RequestedItemId::VirtualPerson(_)))
    }

    pub(super) fn has_system_roots(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, RequestedItemId::SystemRoot(_)))
    }

    pub(super) fn virtual_person_ids(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                RequestedItemId::VirtualPerson(id) => Some(id.as_str()),
                RequestedItemId::Resource(_) | RequestedItemId::SystemRoot(_) => None,
            })
            .collect()
    }
}

/// The public-ID middleware translates persisted media resources to UUIDs.
/// Virtual Person IDs intentionally remain decimal because they are derived
/// from people in metadata rather than backed by a media_items row.
pub(super) fn parse_requested_item_ids(value: Option<&str>) -> AppResult<RequestedItemIds> {
    let mut requested = RequestedItemIds::default();
    for id in csv_values(value) {
        if let Ok(resource_id) = Uuid::parse_str(&id) {
            requested
                .entries
                .push(RequestedItemId::Resource(resource_id));
            requested.resources.push(resource_id);
        } else if let Some(root) = SystemRootItem::from_id(&id) {
            requested.entries.push(RequestedItemId::SystemRoot(root));
        } else if id.parse::<i64>().is_ok() {
            requested.entries.push(RequestedItemId::VirtualPerson(id));
        } else {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            });
        }
    }
    Ok(requested)
}

pub(super) async fn query_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(mut q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    // `LibraryId` is accepted by Emby's Items query surface but does not
    // restrict either the root browse or recursive result set. Drop it before
    // every downstream branch so it cannot subtly suppress virtual people or
    // change pagination while appearing to be ignored.
    q.library_id = None;
    let recursive = q.recursive.unwrap_or(false);
    let requested_user_id = parse_emby_query_user_id(q.user_id.as_deref())?;
    if let Some(user_id) = requested_user_id {
        if !auth.is_admin && auth.user_id != user_id {
            return Err(AppError::Forbidden(
                "Cannot access another user's items".into(),
            ));
        }
    }
    let root_mode = root_browse_mode(&state, q.parent_id.as_deref()).await?;
    let is_root_request = root_mode.is_some()
        && if requested_user_id.is_some() {
            is_user_root_items_request(&q, recursive)
        } else {
            is_root_items_request(&q, recursive)
        };
    if is_root_request {
        return root_items_response(
            &state,
            requested_user_id.unwrap_or(auth.user_id),
            requested_user_id.is_some(),
            root_mode.expect("root mode is checked above"),
            &q,
        )
        .await;
    }
    let requested_item_ids = parse_requested_item_ids(q.ids.as_deref())?;
    let requested_ids = requested_item_ids.resources.clone();
    let visibility_user_id = requested_user_id.unwrap_or(auth.user_id);
    if is_playlist_only_request(&q) {
        let (items, total) = playlist_folder_items(
            &state,
            visibility_user_id,
            q.start_index.unwrap_or(0),
            q.limit,
            &requested_ids,
            !requested_item_ids.entries.is_empty(),
            q.search_term.as_deref(),
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            q.is_folder,
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if is_box_set_only_request(&q) {
        if !requested_item_ids.entries.is_empty() && requested_ids.is_empty() {
            return Ok(Json(json!({
                "Items": [],
                "TotalRecordCount": total_record_count(&q, 0),
            })));
        }
        let (items, total) = collection_box_sets(
            &state,
            visibility_user_id,
            auth.is_admin,
            requested_user_id.is_some() && q.enable_user_data != Some(false),
            requested_is_favorite(&q),
            q.start_index.unwrap_or(0),
            q.limit,
            &csv_uuids(q.list_item_ids.as_deref())?,
            &requested_ids,
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
    {
        if let Some((items, total)) =
            collection_child_items(&state, parent_id, visibility_user_id, auth.is_admin, &q).await?
        {
            let total = paged_total_record_count(&q, total, items.len());
            return Ok(Json(json!({
                "Items": items,
                "TotalRecordCount": total,
            })));
        }
    }
    let sort_by = q.sort_by.clone();
    let sort_order = q.sort_order.clone();
    let start_index = q.start_index.unwrap_or(0);
    let limit = q.limit;
    let search_term = q.search_term.clone();
    let requested_collections = collections_requested_by_id(&state, &requested_ids).await?;
    let requested_collection_ids: Vec<Uuid> = requested_collections
        .iter()
        .map(|collection| collection.id)
        .collect();
    let include_requested_collections =
        !requested_collection_ids.is_empty() && collection_type_is_allowed(&q);
    let requested_media_ids: Vec<Uuid> = requested_ids
        .iter()
        .copied()
        .filter(|id| !requested_collection_ids.contains(id))
        .collect();
    let query_requested_ids = (!requested_item_ids.entries.is_empty()).then(|| {
        if requested_media_ids.is_empty() {
            vec![Uuid::nil()]
        } else {
            requested_media_ids.clone()
        }
    });
    let is_favorite = requested_is_favorite(&q);
    let is_played = requested_is_played(&q);
    let is_resumable = requested_is_resumable(&q);
    let mut query = ItemQuery {
        sort_by: sort_by.clone(),
        sort_order: sort_order.clone(),
        start_index,
        limit,
        skip_total_count: q.enable_total_record_count == Some(false),
        // Generic /Items stays physical unless it is evaluated in a user's
        // browse context. Emby only applies playback grouping there.
        collapse_media_versions: requested_user_id.is_some(),
        is_folder: requested_is_folder(&q),
        name_contains: search_term.clone(),
        is_played,
        is_favorite,
        is_resumable,
        ids: query_requested_ids,
        ..Default::default()
    };
    apply_metadata_item_filters(&q, &mut query)?;

    let visible_libraries = visible_library_ids(&state, visibility_user_id).await?;
    query.library_ids = Some(visible_libraries.clone());
    query.parental_rating_limit = parental_rating_limit(&state, visibility_user_id).await?;
    apply_tag_visibility_policy(&state, visibility_user_id, &mut query).await?;

    if requested_user_id.is_some() {
        query.user_id = requested_user_id;
    } else if is_played.is_some() || is_favorite.is_some() || is_resumable.is_some() {
        query.user_id = Some(visibility_user_id);
    }
    let mut root_library_type = None;
    if let Some(pid) = q.parent_id.as_deref() {
        root_library_type =
            apply_parent_or_library_filter(&state, &mut query, pid, recursive).await?;
    }
    apply_shared_items_query_filters(&state, &q, &mut query, &visible_libraries).await?;
    apply_root_library_browse_type(
        &mut query,
        root_library_type.as_deref(),
        search_term.as_deref(),
        recursive,
    );

    // Emby applies pagination after merging the explicitly requested media
    // items and BoxSets, rather than paginating each backing store separately.
    let include_requested_virtual_people = requested_item_ids.has_virtual_people()
        && should_include_requested_virtual_people(&q, false);
    let include_requested_system_roots = requested_item_ids.has_system_roots();
    if include_requested_collections
        || include_requested_virtual_people
        || include_requested_system_roots
    {
        query.start_index = 0;
        query.limit = None;
    }

    let include_people = should_include_people_in_mixed_items(&q, &query);
    if include_people && let Some(limit) = limit {
        query.start_index = 0;
        query.limit = Some(start_index.saturating_add(limit).max(0));
    }

    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let mut rows = result.items;
    sort_media_rows_by_requested_ids(&mut rows, &requested_ids);
    let requested_positions = include_requested_collections
        .then(|| requested_item_positions(&requested_ids, &requested_collections, &rows));
    let requested_media_public_ids: HashMap<Uuid, String> = rows
        .iter()
        .map(|row| (row.id, row.public_id.to_string()))
        .collect();
    let projection = if search_term
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty())
    {
        ItemProjection::Search
    } else {
        ItemProjection::Browse
    };
    let mut items = rows_to_list_dtos_off_thread(
        &state,
        rows,
        Some(server_id),
        projection,
        q.fields.as_deref(),
    )
    .await?;
    attach_tv_folder_metadata_for_projection(
        &state,
        &mut items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
    )
    .await?;
    if q.enable_user_data != Some(false) {
        if let Some(user_id) = query.user_id {
            attach_user_data_to_items(&state, &mut items, user_id).await?;
            attach_tv_folder_counts(&state, &mut items, user_id).await?;
        }
    } else {
        apply_user_download_policy_to_items(&state, &mut items, visibility_user_id).await?;
    }
    if search_term
        .as_deref()
        .map(str::trim)
        .is_some_and(|term| !term.is_empty())
    {
        attach_folder_runtime_ticks(&state, &mut items).await?;
    }
    if include_people {
        let mut projected: Vec<Value> = project_items_with_image_options(
            items,
            projection,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        );
        let requested_count = start_index.saturating_add(limit.unwrap_or(i64::MAX)).max(0);
        let (people, people_total) = if can_page_virtual_people_in_database(&query) {
            projected_people_page_for_mixed_items(
                &state,
                &query,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
                requested_count,
                !query.skip_total_count,
            )
            .await?
        } else {
            let people = projected_people_for_mixed_items(
                &state,
                visibility_user_id,
                search_term.as_deref(),
                &query,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            )
            .await?;
            let total = people.len() as i64;
            (people, total)
        };
        let total = result.total_count + people_total;
        projected.extend(people);
        sort_projected_items(&mut projected, sort_by.as_deref(), sort_order.as_deref());
        if emby_db::repo::items::SortSpec::parse(sort_by.as_deref(), sort_order.as_deref())
            .is_primary_date_created()
        {
            remove_person_aspect_ratio(&mut projected);
        }
        if search_term
            .as_deref()
            .map(str::trim)
            .map_or(true, |term| term.is_empty())
        {
            remove_series_runtime_ticks(&mut projected);
        }
        let start = start_index.max(0) as usize;
        let take = limit.unwrap_or(i64::MAX).max(0) as usize;
        let items: Vec<Value> = projected.into_iter().skip(start).take(take).collect();
        let total = paged_total_record_count(&q, total as i32, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total
        })));
    }

    let projection = if search_term
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty())
    {
        ItemProjection::Search
    } else {
        ItemProjection::Browse
    };
    let mut items = project_items_with_image_options(
        items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    if search_term
        .as_deref()
        .map(str::trim)
        .map_or(true, |term| term.is_empty())
    {
        remove_series_runtime_ticks(&mut items);
    }
    if include_requested_virtual_people || include_requested_system_roots {
        let requested_person_ids = requested_item_ids.virtual_person_ids();
        let mut virtual_items = if include_requested_virtual_people {
            projected_requested_virtual_people(
                &state,
                visibility_user_id,
                &requested_person_ids,
                &query,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            )
            .await?
        } else {
            Vec::new()
        };
        if include_requested_system_roots {
            virtual_items.extend(selected_system_root_items(
                &state,
                &requested_item_ids.entries,
                &q,
            ));
        }
        let (collections, _) = if include_requested_collections {
            collection_box_sets(
                &state,
                visibility_user_id,
                auth.is_admin,
                requested_user_id.is_some() && q.enable_user_data != Some(false),
                requested_is_favorite(&q),
                0,
                None,
                &csv_uuids(q.list_item_ids.as_deref())?,
                &requested_collection_ids,
                None,
                None,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            )
            .await?
        } else {
            (Vec::new(), 0)
        };
        let positions = requested_item_positions_with_virtual_entries(
            &requested_item_ids.entries,
            &requested_collections,
            &requested_media_public_ids,
            &virtual_items,
        );
        let (items, total) = merge_requested_items_with_virtual_entries(
            items,
            collections,
            virtual_items,
            &positions,
            start_index,
            limit,
        );
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if let Some(positions) = requested_positions {
        let (collections, _) = collection_box_sets(
            &state,
            visibility_user_id,
            auth.is_admin,
            requested_user_id.is_some() && q.enable_user_data != Some(false),
            requested_is_favorite(&q),
            0,
            None,
            &csv_uuids(q.list_item_ids.as_deref())?,
            &requested_collection_ids,
            None,
            None,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let (items, total) =
            merge_requested_collection_items(items, collections, &positions, start_index, limit);
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    let total = paged_total_record_count(&q, result.total_count as i32, items.len());
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

pub(super) async fn get_item_counts(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ItemCountsQuery>,
) -> AppResult<axum::response::Response> {
    let user_id = parse_emby_query_user_id(q.user_id.as_deref())?;
    if let Some(user_id) = user_id
        && !auth.is_admin
        && auth.user_id != user_id
    {
        return Err(AppError::Forbidden(
            "Cannot access another user's item counts".into(),
        ));
    }
    if q.is_favorite.is_some() && user_id.is_none() {
        // The reference server reaches its SQLite layer without a user context and
        // exposes this exact status, media type, and message.
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain")],
            "Exception of type 'SQLitePCL.pretty.SQLiteException' was thrown.",
        )
            .into_response());
    }

    let visibility_user_id = user_id.unwrap_or(auth.user_id);
    let visible_libraries = visible_library_ids(&state, visibility_user_id).await?;
    let mut library_ids = visible_libraries.clone();
    library_ids.sort_unstable();
    let favorite_scope = match q.is_favorite {
        Some(true) => "true",
        Some(false) => "false",
        None => "all",
    };
    let cache_key = format!(
        "item-counts:{visibility_user_id}:favorite={favorite_scope}:libraries={}",
        hex::encode(sha2::Sha256::digest(
            library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>()
        ))
    );
    if let Some(value) = state
        .cached_user_media_read_json(visibility_user_id, &cache_key)
        .await
    {
        return Ok(Json(value).into_response());
    }
    // Item counts are requested by several client startup views at once. A
    // per-key lock turns a cold Redis miss into one aggregate query instead
    // of making every concurrent login scan the same visible libraries.
    let cache_lock = state.media_read_cache_lock(cache_key.clone()).await;
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state
        .cached_user_media_read_json(visibility_user_id, &cache_key)
        .await
    {
        return Ok(Json(value).into_response());
    }
    let counts = emby_db::repo::items::count_by_type_for_user_in_libraries(
        &state.db,
        None,
        Some(&visible_libraries),
        user_id,
        q.is_favorite,
    )
    .await?;
    let mut result = ItemCounts::default();
    for (t, c) in counts {
        match t.as_str() {
            "Movie" => result.movie_count = c as i32,
            "Series" => result.series_count = c as i32,
            "Episode" => result.episode_count = c as i32,
            "Audio" => result.song_count = c as i32,
            "MusicAlbum" => result.album_count = c as i32,
            "MusicArtist" => result.artist_count = c as i32,
            "MusicVideo" => result.music_video_count = c as i32,
            "Trailer" => result.trailer_count = c as i32,
            "BoxSet" => result.box_set_count = c as i32,
            "Book" => result.book_count = c as i32,
            _ => result.item_count += c as i32,
        }
    }
    let value = serde_json::to_value(result)
        .map_err(|error| AppError::InternalError(format!("Cannot encode item counts: {error}")))?;
    let ttl = if q.is_favorite.is_some() { 10 } else { 60 };
    state
        .cache_user_media_read_json(
            visibility_user_id,
            &cache_key,
            &value,
            Duration::from_secs(ttl),
        )
        .await;
    Ok(Json(value).into_response())
}

pub(super) async fn get_item_prefixes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_query_user_id(q.user_id.as_deref())?.unwrap_or(auth.user_id);
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's item prefixes".into(),
        ));
    }
    let visible_libraries = visible_library_ids(&state, user_id).await?;
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let recursive = q.recursive.unwrap_or(true);
    let include_types = q.include_item_types.as_deref().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
    });
    let mut library_ids = visible_libraries.clone();
    library_ids.sort_unstable();
    let mut cache_types = include_types.clone().unwrap_or_default();
    cache_types.sort();
    // Prefixes depend only on visible libraries + optional parent/type scope.
    let cache_key = format!(
        "item-prefixes:libraries={}:parent={}:recursive={}:types={}",
        hex::encode(sha2::Sha256::digest(
            library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        )),
        parent_id.map(|id| id.to_string()).unwrap_or_default(),
        recursive,
        cache_types.join(","),
    );
    if let Some(value) = state.cached_media_read_json(&cache_key).await {
        return Ok(Json(value).into_response());
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone()).await;
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state.cached_media_read_json(&cache_key).await {
        return Ok(Json(value).into_response());
    }
    let rows = emby_db::repo::taxonomy::list_name_prefixes(
        &state.db,
        &visible_libraries,
        include_types.as_deref(),
        parent_id,
        recursive,
    )
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .filter(|prefix| !prefix.is_empty())
        .map(|prefix| json!({ "Name": prefix }))
        .collect();
    let value = Value::Array(items);
    state
        .cache_media_read_json(&cache_key, &value, Duration::from_secs(60))
        .await;
    Ok(Json(value).into_response())
}

/// Legacy Emby exposes this route but the current reference server always
/// returns an empty JSON array, regardless of the optional query parameters.
/// It is a GET-only endpoint; non-GET methods use the normal file-not-found
/// response rather than Axum's automatic HEAD or 405 behavior.
pub(super) async fn get_search_hints(
    method: Method,
    Extension(_auth): Extension<AuthenticatedUser>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if method == Method::GET {
        return Json(Vec::<Value>::new()).into_response();
    }
    if method == Method::HEAD {
        return crate::router::emby_file_not_found_head_response(uri.path());
    }
    crate::router::emby_file_not_found_response(uri.path())
}

pub(super) async fn get_items_intros(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    let rows = emby_db::repo::items::list_episode_intros(&state.db).await?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, path, start, end)| intro_debug_info(id, &path, start, end))
            .collect::<Vec<_>>(),
    ))
}

pub(super) fn intro_debug_info(id: i64, path: &str, start: i64, end: i64) -> Value {
    json!({
        "Id": id,
        "Path": path,
        "Start": start,
        "End": end
    })
}

pub(super) async fn update_items_access(
    Extension(auth): Extension<AuthenticatedUser>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    if auth.user_id.is_nil() {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        });
    }

    let user_id_values = body
        .get("UserIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for user_id in user_id_values {
        Uuid::parse_str(user_id).map_err(|_| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        })?;
    }

    // Emby keeps item-level share grants separate from library policy. Plain
    // video-library items have no share state to update, so this route is a
    // successful compatibility operation rather than a library-wide policy
    // mutation. Library visibility remains exclusively controlled by the
    // user policy endpoints.
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn leave_shared_item(
    Extension(_auth): Extension<AuthenticatedUser>,
) -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

pub(super) async fn require_existing_item_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    let uid = crate::middleware::public_ids::resolve_media_resource_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    emby_db::repo::items::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    Ok(uid)
}

pub(super) async fn parse_item_resource_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    crate::middleware::public_ids::resolve_media_resource_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) async fn get_item_without_user(OriginalUri(uri): OriginalUri) -> Response {
    crate::router::emby_file_not_found_response(uri.path())
}

pub(super) async fn get_item_without_user_head(OriginalUri(uri): OriginalUri) -> Response {
    crate::router::emby_file_not_found_head_response(uri.path())
}

pub(super) fn empty_item_query_result() -> Json<Value> {
    Json(json!({
        "Items": [],
        "TotalRecordCount": 0
    }))
}

pub(super) async fn get_critic_reviews(Path(_id): Path<String>) -> AppResult<impl IntoResponse> {
    // The reference server currently treats critic reviews as an optional
    // provider result: even malformed or unknown item IDs yield this empty
    // envelope rather than an item-resolution error.
    Ok(empty_item_query_result())
}

pub(super) async fn get_instant_mix(Path(id): Path<String>) -> AppResult<impl IntoResponse> {
    if !crate::middleware::public_ids::is_well_formed_media_resource_id(&id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    // InstantMix is empty on the reference server when no mix provider is
    // configured, including for a well-formed resource ID that does not exist.
    Ok(empty_item_query_result())
}

pub(super) async fn make_item_private(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    set_item_public(&state, &id, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn make_item_public(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    set_item_public(&state, &id, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn set_item_public(state: &ApiState, id: &str, is_public: bool) -> AppResult<()> {
    let uid = require_existing_item_id(state, id).await?;
    emby_db::repo::items::set_item_public(&state.db, uid, is_public).await?;
    state.invalidate_media_read_cache().await;
    Ok(())
}

pub(super) fn is_recursive_person_only_items_request(q: &ItemsQuery, recursive: bool) -> bool {
    recursive
        && requested_item_types_are_only_person(q)
        && !requested_item_types_exclude_person(q)
        && q.parent_id.is_none()
        && q.library_id.is_none()
        && q.ids.is_none()
        && q.list_item_ids.is_none()
}

pub(super) async fn user_person_only_items(
    state: &ApiState,
    user_id: Uuid,
    q: &ItemsQuery,
) -> AppResult<Json<Value>> {
    let mut query = ItemQuery {
        user_id: Some(user_id),
        sort_by: q.sort_by.clone(),
        sort_order: q.sort_order.clone(),
        is_folder: requested_is_folder(q),
        name_contains: q.search_term.clone(),
        is_played: requested_is_played(q),
        is_favorite: requested_is_favorite(q),
        ..Default::default()
    };
    apply_metadata_item_filters(q, &mut query)?;
    query.library_ids = Some(visible_library_ids(state, user_id).await?);
    query.parental_rating_limit = parental_rating_limit(state, user_id).await?;
    apply_tag_visibility_policy(state, user_id, &mut query).await?;

    if can_page_virtual_people_in_database(&query) {
        let library_ids = query.library_ids.as_deref().unwrap_or_default();
        let start = q.start_index.unwrap_or(0).max(0);
        let take = q.limit.unwrap_or(i64::MAX).max(0);
        let search_term = q
            .search_term
            .as_deref()
            .map(str::trim)
            .filter(|term| !term.is_empty());
        let sort_spec =
            emby_db::repo::items::SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref());
        let sort_by_date_created = sort_spec.is_primary_date_created();
        let descending = sort_spec.primary_direction.is_descending();
        let rows = match query.is_favorite {
            Some(is_favorite) => {
                emby_db::repo::people::list_page_by_favorite_in_libraries(
                    &state.db,
                    user_id,
                    is_favorite,
                    library_ids,
                    search_term,
                    sort_by_date_created,
                    descending,
                    start,
                    take,
                )
                .await?
            }
            None => {
                emby_db::repo::people::list_page_in_libraries(
                    &state.db,
                    library_ids,
                    search_term,
                    sort_by_date_created,
                    descending,
                    start,
                    take,
                )
                .await?
            }
        };
        let items = project_person_rows_with_user_data(
            state,
            user_id,
            rows,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = if q.enable_total_record_count == Some(false) {
            0
        } else {
            match query.is_favorite {
                Some(is_favorite) => {
                    emby_db::repo::people::count_by_favorite_in_libraries(
                        &state.db,
                        user_id,
                        is_favorite,
                        library_ids,
                        search_term,
                    )
                    .await? as i32
                }
                None => {
                    emby_db::repo::people::count_in_libraries(&state.db, library_ids, search_term)
                        .await? as i32
                }
            }
        };
        let total = paged_total_record_count(q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }

    let mut people = projected_people_for_mixed_items(
        state,
        user_id,
        q.search_term.as_deref(),
        &query,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    )
    .await?;
    sort_projected_items(&mut people, q.sort_by.as_deref(), q.sort_order.as_deref());
    let total = people.len() as i32;
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    let take = q.limit.unwrap_or(i64::MAX).max(0) as usize;
    let items = people
        .into_iter()
        .skip(start)
        .take(take)
        .collect::<Vec<_>>();
    let total = paged_total_record_count(q, total, items.len());

    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total,
    })))
}

pub(super) async fn get_user_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(mut q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    // See the unscoped route: Emby ignores this argument across the user
    // Items endpoint too, including recursive requests.
    q.library_id = None;
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    // The normal virtualized-library browse asks for the same 50-item pages
    // again as the user scrolls back.  Keep those complete per-user responses
    // in Redis: their user state is invalidated with every play/favourite or
    // policy change, while a short TTL and Redis LRU cap the total footprint.
    let cache_key = user_items_page_cache_key(user_id, &q);
    if let Some(cache_key) = cache_key.as_deref()
        && let Some(value) = state.cached_user_media_read_json(user_id, cache_key).await
    {
        return Ok(Json(value));
    }
    let cache_lock = match cache_key.as_deref() {
        Some(cache_key) => Some(state.media_read_cache_lock(cache_key.to_owned()).await),
        None => None,
    };
    let _cache_lock_guard = match cache_lock.as_ref() {
        Some(cache_lock) => Some(cache_lock.lock().await),
        None => None,
    };
    if let Some(cache_key) = cache_key.as_deref()
        && let Some(value) = state.cached_user_media_read_json(user_id, cache_key).await
    {
        return Ok(Json(value));
    }
    let recursive = q.recursive.unwrap_or(false);
    let root_mode = root_browse_mode(&state, q.parent_id.as_deref()).await?;
    if root_mode.is_some() && is_user_root_items_request(&q, recursive) {
        return root_items_response(
            &state,
            user_id,
            true,
            root_mode.expect("root mode is checked above"),
            &q,
        )
        .await;
    }
    if is_recursive_person_only_items_request(&q, recursive) {
        return user_person_only_items(&state, user_id, &q).await;
    }
    let requested_item_ids = parse_requested_item_ids(q.ids.as_deref())?;
    let requested_ids = requested_item_ids.resources.clone();
    if is_playlist_only_request(&q) {
        let (items, total) = playlist_folder_items(
            &state,
            user_id,
            q.start_index.unwrap_or(0),
            q.limit,
            &requested_ids,
            !requested_item_ids.entries.is_empty(),
            q.search_term.as_deref(),
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            q.is_folder,
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if is_box_set_only_request(&q) {
        if !requested_item_ids.entries.is_empty() && requested_ids.is_empty() {
            return Ok(Json(json!({
                "Items": [],
                "TotalRecordCount": total_record_count(&q, 0),
            })));
        }
        let (items, total) = collection_box_sets(
            &state,
            user_id,
            false,
            q.enable_user_data != Some(false),
            requested_is_favorite(&q),
            q.start_index.unwrap_or(0),
            q.limit,
            &csv_uuids(q.list_item_ids.as_deref())?,
            &requested_ids,
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
    {
        if let Some((items, total)) =
            collection_child_items(&state, parent_id, user_id, false, &q).await?
        {
            let total = paged_total_record_count(&q, total, items.len());
            return Ok(Json(json!({
                "Items": items,
                "TotalRecordCount": total,
            })));
        }
    }
    let requested_collections = collections_requested_by_id(&state, &requested_ids).await?;
    let requested_collection_ids: Vec<Uuid> = requested_collections
        .iter()
        .map(|collection| collection.id)
        .collect();
    let include_requested_collections =
        !requested_collection_ids.is_empty() && collection_type_is_allowed(&q);
    let requested_media_ids: Vec<Uuid> = requested_ids
        .iter()
        .copied()
        .filter(|id| !requested_collection_ids.contains(id))
        .collect();
    let query_requested_ids = (!requested_item_ids.entries.is_empty()).then(|| {
        if requested_media_ids.is_empty() {
            vec![Uuid::nil()]
        } else {
            requested_media_ids.clone()
        }
    });
    let start_index = q.start_index.unwrap_or(0);
    let limit = q.limit;
    let is_favorite = requested_is_favorite(&q);
    let is_played = requested_is_played(&q);
    let is_resumable = requested_is_resumable(&q);
    let mut query = ItemQuery {
        user_id: Some(user_id),
        sort_by: q.sort_by.clone(),
        sort_order: q.sort_order.clone(),
        start_index,
        limit,
        collapse_media_versions: true,
        is_folder: requested_is_folder(&q),
        has_subtitles: q.has_subtitles,
        name_contains: q.search_term.clone(),
        is_played,
        is_favorite,
        is_resumable,
        ids: query_requested_ids,
        ..Default::default()
    };
    apply_metadata_item_filters(&q, &mut query)?;
    let visible_libraries = visible_library_ids(&state, user_id).await?;
    query.library_ids = Some(visible_libraries.clone());
    query.parental_rating_limit = parental_rating_limit(&state, user_id).await?;
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let mut root_library_type = None;
    if let Some(pid) = q.parent_id.as_deref() {
        root_library_type =
            apply_parent_or_library_filter(&state, &mut query, pid, recursive).await?;
    }
    apply_shared_items_query_filters(&state, &q, &mut query, &visible_libraries).await?;
    let search_term_for_root = query.name_contains.clone();
    apply_root_library_browse_type(
        &mut query,
        root_library_type.as_deref(),
        search_term_for_root.as_deref(),
        recursive,
    );
    let include_requested_virtual_people = requested_item_ids.has_virtual_people()
        && should_include_requested_virtual_people(&q, true);
    if include_requested_collections || include_requested_virtual_people {
        query.start_index = 0;
        query.limit = None;
    }
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let mut rows = result.items;
    sort_media_rows_by_requested_ids(&mut rows, &requested_ids);
    let requested_positions = include_requested_collections
        .then(|| requested_item_positions(&requested_ids, &requested_collections, &rows));
    let requested_media_public_ids: HashMap<Uuid, String> = rows
        .iter()
        .map(|row| (row.id, row.public_id.to_string()))
        .collect();
    let projection = if search_term_for_root
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty())
    {
        ItemProjection::Search
    } else {
        ItemProjection::Browse
    };
    let mut items = rows_to_list_dtos_off_thread(
        &state,
        rows,
        Some(server_id),
        projection,
        q.fields.as_deref(),
    )
    .await?;
    attach_tv_folder_metadata_for_projection(
        &state,
        &mut items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
    )
    .await?;
    if search_term_for_root
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty())
    {
        attach_folder_runtime_ticks(&state, &mut items).await?;
    }
    if q.enable_user_data != Some(false) {
        attach_user_data_to_items(&state, &mut items, user_id).await?;
        attach_tv_folder_counts(&state, &mut items, user_id).await?;
    } else {
        apply_user_download_policy_to_items(&state, &mut items, user_id).await?;
    }
    let items = project_items_with_image_options(
        items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    if include_requested_virtual_people {
        let requested_person_ids = requested_item_ids.virtual_person_ids();
        let people = projected_requested_virtual_people(
            &state,
            user_id,
            &requested_person_ids,
            &query,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let (collections, _) = if include_requested_collections {
            collection_box_sets(
                &state,
                user_id,
                false,
                q.enable_user_data != Some(false),
                requested_is_favorite(&q),
                0,
                None,
                &csv_uuids(q.list_item_ids.as_deref())?,
                &requested_collection_ids,
                None,
                None,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            )
            .await?
        } else {
            (Vec::new(), 0)
        };
        let positions = requested_item_positions_with_virtual_entries(
            &requested_item_ids.entries,
            &requested_collections,
            &requested_media_public_ids,
            &people,
        );
        let (items, total) = merge_requested_items_with_virtual_entries(
            items,
            collections,
            people,
            &positions,
            start_index,
            limit,
        );
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    if let Some(positions) = requested_positions {
        let (collections, _) = collection_box_sets(
            &state,
            user_id,
            false,
            q.enable_user_data != Some(false),
            requested_is_favorite(&q),
            0,
            None,
            &csv_uuids(q.list_item_ids.as_deref())?,
            &requested_collection_ids,
            None,
            None,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let (items, total) =
            merge_requested_collection_items(items, collections, &positions, start_index, limit);
        let total = paged_total_record_count(&q, total, items.len());
        return Ok(Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })));
    }
    let total = paged_total_record_count(&q, result.total_count as i32, items.len());
    let value = json!({
        "Items": items,
        "TotalRecordCount": total
    });
    if let Some(cache_key) = cache_key.as_deref() {
        state
            .cache_user_media_read_json(user_id, cache_key, &value, Duration::from_secs(30))
            .await;
    }
    Ok(Json(value))
}

pub(super) fn user_items_page_cache_key(user_id: Uuid, q: &ItemsQuery) -> Option<String> {
    let parent_id = q.parent_id.as_deref()?.trim();
    if parent_id.is_empty()
        || q.recursive != Some(true)
        || q.search_term
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || q.ids
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || q.list_item_ids
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || q.person_ids
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || q.persons
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        return None;
    }
    let Some(limit) = q.limit else {
        return None;
    };
    if !(1..=100).contains(&limit) || q.start_index.unwrap_or_default() < 0 {
        return None;
    }
    let encoded = serde_json::to_vec(q).ok()?;
    Some(format!(
        "user-library-page:{user_id}:{}",
        hex::encode(sha2::Sha256::digest(encoded))
    ))
}

pub(super) async fn get_user_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<Response> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    match id_str.as_str() {
        "1" => return Ok(Json(aggregate_root_item_value(&state, user_id).await?).into_response()),
        "2" => return Ok(Json(user_root_item_value(&state, user_id).await?).into_response()),
        _ => {}
    }
    let is_well_formed_resource_id =
        Uuid::parse_str(&id_str).is_ok() || id_str.parse::<i64>().is_ok();
    let resource =
        match crate::middleware::public_ids::resolve_media_resource_cached(&state.inner, &id_str)
            .await?
        {
            Some(resource) => resource,
            None => {
                let mut dto = match find_person_item_dto_for_user(&state, user_id, &id_str).await? {
                    Some(dto) => dto,
                    None if !is_well_formed_resource_id => {
                        return Err(AppError::PlainText {
                            status: StatusCode::INTERNAL_SERVER_ERROR,
                            message: "Unrecognized Guid format.".into(),
                        });
                    }
                    None => return Err(AppError::NotFound(format!("Item {id_str} not found"))),
                };
                attach_user_data(&state, &mut dto, user_id).await?;
                return Ok(Json(project_item_dto_with_image_options(
                    dto,
                    ItemProjection::Detail,
                    None,
                    None,
                    None,
                    None,
                ))
                .into_response());
            }
        };
    let item_id = match resource.kind {
        MediaResourceKind::MediaVersion => resource.id,
        MediaResourceKind::Collection => {
            let collection = collection_detail_item(&state, user_id, auth.is_admin, resource.id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(collection).into_response());
        }
        MediaResourceKind::Playlist => {
            let playlist = playlist_detail_item(&state, user_id, auth.is_admin, resource.id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(playlist).into_response());
        }
        MediaResourceKind::Library => {
            let library = library_detail_item(&state, user_id, resource.id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(library).into_response());
        }
    };
    let row = item_if_accessible(&state, user_id, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
    let user_cache_key = user_item_detail_cache_key(item_id);
    let local_user_cache_key = local_user_item_detail_cache_key(user_id, item_id);
    if let Some(value) = state.cached_item_detail_response_locally(&local_user_cache_key) {
        return Ok(([(header::CONTENT_TYPE, "application/json")], value).into_response());
    }
    if let Some(value) = state
        .cached_user_media_read_json(user_id, &user_cache_key)
        .await
    {
        let bytes = Bytes::from(serde_json::to_vec(&value).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?);
        state.cache_item_detail_response_locally(
            local_user_cache_key.clone(),
            bytes.clone(),
            ITEM_DETAIL_USER_CACHE_TTL,
        );
        return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }
    let user_cache_lock = state.media_read_cache_lock(user_cache_key.clone()).await;
    let _user_cache_lock_guard = user_cache_lock.lock().await;
    if let Some(value) = state
        .cached_user_media_read_json(user_id, &user_cache_key)
        .await
    {
        let bytes = Bytes::from(serde_json::to_vec(&value).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?);
        state.cache_item_detail_response_locally(
            local_user_cache_key.clone(),
            bytes.clone(),
            ITEM_DETAIL_USER_CACHE_TTL,
        );
        return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }
    let mut payload = item_detail_payload(&state, row).await?;
    let downloads_allowed = policy_denied_user_name(&state, user_id, "EnableContentDownloading")
        .await?
        .is_none();
    attach_user_data_to_detail_payload(&state, &mut payload, user_id, item_id, downloads_allowed)
        .await?;
    // Series and seasons expose per-user watched counters. They are added
    // after the shared payload so cache contents remain strictly user-neutral.
    if matches!(
        payload.get("Type").and_then(Value::as_str),
        Some("Series" | "Season")
    ) {
        let mut dto: BaseItemDto = serde_json::from_value(payload.clone()).map_err(|error| {
            AppError::InternalError(format!("Cannot decode cached item detail: {error}"))
        })?;
        attach_tv_folder_counts(&state, std::slice::from_mut(&mut dto), user_id).await?;
        payload = serde_json::to_value(dto).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?;
    }
    state
        .cache_user_media_read_json(
            user_id,
            &user_cache_key,
            &payload,
            ITEM_DETAIL_USER_CACHE_TTL,
        )
        .await;
    let bytes =
        Bytes::from(serde_json::to_vec(&payload).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?);
    state.cache_item_detail_response_locally(
        local_user_cache_key,
        bytes.clone(),
        ITEM_DETAIL_USER_CACHE_TTL,
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct LatestQuery {
    pub(super) parent_id: Option<String>,
    pub(super) include_item_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(super) limit: Option<i64>,
    pub(super) fields: Option<String>,
    pub(super) enable_images: Option<bool>,
    pub(super) enable_image_types: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) image_type_limit: Option<i32>,
    pub(super) enable_user_data: Option<bool>,
    pub(super) group_items: Option<bool>,
    pub(super) is_played: Option<bool>,
}

pub(super) async fn get_latest_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<LatestQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    let mut query = ItemQuery {
        user_id: Some(user_id),
        sort_by: Some("DateCreated".into()),
        sort_order: Some("Descending".into()),
        limit: q.limit,
        collapse_media_versions: true,
        skip_total_count: true,
        is_played: q.is_played,
        ..Default::default()
    };
    let visible_library_ids = visible_library_ids(&state, user_id).await?;
    query.library_ids = Some(visible_library_ids.clone());
    query.parental_rating_limit = parental_rating_limit(&state, user_id).await?;
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let mut library_type = None;
    let mut parent_media_type = None;
    let mut parent_media_series_id = None;
    let mut parent_media_id = None;
    if let Some(pid) = q.parent_id.as_deref() {
        let parent_id = Uuid::parse_str(pid)
            .map_err(|_| AppError::ValidationError("Invalid parent ID".into()))?;
        if let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, parent_id).await? {
            library_type = Some(library.r#type);
            query.library_id = Some(parent_id);
        } else if let Some(parent) = emby_db::repo::items::get_by_id(&state.db, parent_id).await? {
            parent_media_type = Some(parent.r#type);
            parent_media_series_id = parent.series_id;
            parent_media_id = Some(parent_id);
        } else {
            query.parent_id = Some(parent_id);
        }
    }
    let group_items = q.group_items.unwrap_or(true);
    let requested_types = csv_values(q.include_item_types.as_deref());
    let item_parent_scope = matches!(
        parent_media_type.as_deref(),
        Some("Series") | Some("Season")
    );
    let item_types = latest_item_types(
        library_type.as_deref(),
        item_parent_scope,
        &requested_types,
        group_items,
    );
    if item_types.is_empty() {
        return Ok(Json(Vec::<Value>::new()).into_response());
    }
    if item_types.iter().any(|item_type| item_type == "Series") {
        query.sort_by = Some("DateLastContentAdded,DateCreated".into());
    }
    if item_types.len() == 1 {
        query.item_type = item_types.into_iter().next();
    } else if !item_types.is_empty() {
        query.item_types = Some(item_types);
    }
    match (parent_media_type.as_deref(), parent_media_id) {
        (Some("Series"), Some(series_id)) if group_items => {
            query.ids = Some(vec![series_id]);
        }
        (Some("Series"), Some(series_id)) => {
            query.series_id = Some(series_id);
        }
        (Some("Season"), Some(_season_id)) if group_items => {
            if let Some(series_id) = parent_media_series_id {
                query.ids = Some(vec![series_id]);
            } else {
                return Ok(Json(Vec::<Value>::new()).into_response());
            }
        }
        (Some("Season"), Some(season_id)) => {
            query.parent_id = Some(season_id);
        }
        _ => {}
    }
    // This projection is static only when the caller explicitly suppresses
    // UserData and does not filter by watched state.  Resume position and
    // watched/favourite changes must never be hidden behind a shared cache.
    let cache_key = if q.enable_user_data == Some(false) && q.is_played.is_none() {
        let mut library_ids = visible_library_ids;
        library_ids.sort_unstable();
        let query_bytes = serde_json::to_vec(&q).map_err(|error| {
            AppError::InternalError(format!("Cannot encode latest-items cache key: {error}"))
        })?;
        let mut digest = sha2::Sha256::new();
        digest.update(query_bytes);
        for id in library_ids {
            digest.update(id.as_bytes());
        }
        Some(format!(
            "latest-items:{user_id}:{}",
            hex::encode(digest.finalize())
        ))
    } else {
        None
    };
    if let Some(cache_key) = cache_key.as_deref()
        && let Some(value) = state.cached_user_media_read_json(user_id, cache_key).await
    {
        return Ok(Json(value).into_response());
    }
    let cache_lock = match cache_key.as_deref() {
        Some(cache_key) => Some(state.media_read_cache_lock(cache_key.to_string()).await),
        None => None,
    };
    let _cache_lock_guard = match cache_lock.as_ref() {
        Some(cache_lock) => Some(cache_lock.lock().await),
        None => None,
    };
    if let Some(cache_key) = cache_key.as_deref()
        && let Some(value) = state.cached_user_media_read_json(user_id, cache_key).await
    {
        return Ok(Json(value).into_response());
    }
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let mut items = rows_to_list_dtos_off_thread(
        &state,
        result.items,
        Some(server_id),
        ItemProjection::Latest,
        q.fields.as_deref(),
    )
    .await?;
    attach_tv_folder_metadata_for_projection(
        &state,
        &mut items,
        ItemProjection::Latest,
        q.fields.as_deref(),
        q.enable_images,
    )
    .await?;
    if q.enable_user_data != Some(false) {
        attach_user_data_to_items(&state, &mut items, user_id).await?;
        attach_tv_folder_counts(&state, &mut items, user_id).await?;
    } else {
        apply_user_download_policy_to_items(&state, &mut items, user_id).await?;
    }
    let items = project_items_with_image_options(
        items,
        ItemProjection::Latest,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    let value = serde_json::to_value(items)
        .map_err(|error| AppError::InternalError(format!("Cannot encode latest items: {error}")))?;
    if let Some(cache_key) = cache_key.as_deref() {
        state
            .cache_user_media_read_json(user_id, cache_key, &value, Duration::from_secs(30))
            .await;
    }
    Ok(Json(value).into_response())
}

pub(crate) fn latest_item_types(
    library_type: Option<&str>,
    item_parent_scope: bool,
    requested_types: &[String],
    group_items: bool,
) -> Vec<String> {
    let has_movie = requested_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Movie"));
    let has_episode = requested_types
        .iter()
        .any(|item_type| item_type.eq_ignore_ascii_case("Episode"));

    if item_parent_scope {
        if group_items {
            return vec!["Series".into()];
        }
        if has_movie && !has_episode {
            return Vec::new();
        }
        return vec!["Episode".into()];
    }

    if group_items {
        return match library_type {
            Some("tvshows") => vec!["Series".into()],
            Some("movies") => vec!["Movie".into()],
            _ => {
                let mut types = Vec::new();
                if has_movie {
                    types.push("Movie".into());
                }
                if has_episode {
                    types.push("Series".into());
                }
                if types.is_empty() {
                    vec!["Movie".into(), "Series".into()]
                } else {
                    types
                }
            }
        };
    }

    let mut raw_types = match library_type {
        Some("tvshows") => vec!["Episode".into()],
        Some("movies") => vec!["Movie".into()],
        _ => vec!["Movie".into(), "Episode".into()],
    };
    if has_movie || has_episode {
        raw_types.retain(|item_type| {
            (item_type == "Movie" && has_movie) || (item_type == "Episode" && has_episode)
        });
    }
    raw_types
}

pub(super) async fn get_resume_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    let start = q.start_index.unwrap_or(0).max(0);
    let take = q.limit.unwrap_or(i64::MAX).max(0);
    let allowed = visible_library_ids(&state, user_id).await?;
    let parent_id = resolve_optional_parent_id(&state.inner, q.parent_id.as_deref()).await?;
    let mut include_types: Vec<String> = csv_values(q.include_item_types.as_deref())
        .into_iter()
        .map(|value| value.to_ascii_lowercase())
        .collect();
    let force_empty =
        if let Some(media_type_items) = resolve_media_types_item_types(q.media_types.as_deref()) {
            if media_type_items.is_empty() {
                true
            } else if include_types.is_empty() {
                include_types = media_type_items
                    .into_iter()
                    .map(|value| value.to_ascii_lowercase())
                    .collect();
                false
            } else {
                include_types.retain(|item_type| {
                    media_type_items
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(item_type))
                });
                include_types.is_empty()
            }
        } else {
            false
        };
    if force_empty {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    }
    let include_types_opt = (!include_types.is_empty()).then_some(include_types);
    let rating_limit = parental_rating_limit(&state, user_id).await?;
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        emby_db::repo::playstate::count_resume_items(
            &state.db,
            user_id,
            &allowed,
            parent_id,
            include_types_opt.as_deref(),
            rating_limit,
        )
        .await? as i32
    };
    let ordered_rows = emby_db::repo::playstate::get_resume_item_page(
        &state.db,
        user_id,
        &allowed,
        parent_id,
        include_types_opt.as_deref(),
        rating_limit,
        start,
        take,
    )
    .await?;
    let server_id = state.config.server_id.as_str();
    let items = rows_to_list_dtos_with_server_id(
        ordered_rows,
        Some(server_id),
        ItemProjection::Browse,
        q.fields.as_deref(),
    );
    let items = super::hierarchy::finalize_item_list(
        &state,
        items,
        user_id,
        super::hierarchy::ItemListOptions {
            projection: ItemProjection::Browse,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: false,
        },
    )
    .await?;
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total_record_count(&q, total)
    })))
}

pub(super) async fn get_local_trailers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    let item_id = parse_item_resource_id(&state, &id_str).await?;
    require_item_access(&state, user_id, item_id).await?;
    let mut query = ItemQuery {
        parent_id: Some(item_id),
        item_type: Some("Trailer".into()),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        ..Default::default()
    };
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let items: Vec<BaseItemDto> = result
        .items
        .into_iter()
        .map(|row| row_to_dto_with_server_id(row, Some(server_id)))
        .collect();
    Ok(Json(items))
}

pub(super) async fn get_special_features(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_emby_path_user_id(&user_id_str)?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    let item_id = parse_item_resource_id(&state, &id_str).await?;
    require_item_access(&state, user_id, item_id).await?;
    let mut query = ItemQuery {
        parent_id: Some(item_id),
        item_type: Some("Clip".into()),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        ..Default::default()
    };
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let items: Vec<BaseItemDto> = result
        .items
        .into_iter()
        .map(|row| row_to_dto_with_server_id(row, Some(server_id)))
        .collect();
    Ok(Json(items))
}

pub(super) async fn get_intros(
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    if Uuid::parse_str(&user_id_str).is_err() || !intro_queue_item_id_is_valid(&id_str) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })))
}

pub(super) fn intro_queue_item_id_is_valid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok() || value.parse::<i64>().is_ok()
}
