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
use std::time::Duration;
use uuid::Uuid;

use super::dto::{
    ITEM_DETAIL_USER_CACHE_TTL, attach_user_data_to_detail_payload, dto_with_playable_versions,
    item_detail_payload, local_user_item_detail_cache_key, row_to_dto_with_server_id,
    rows_to_list_dtos_off_thread, supports_shared_item_detail_cache, user_item_detail_cache_key,
};
use super::hierarchy::{
    BoxSetBrowseFilters, ItemListOptions, ParentOrLibraryOutcome, aggregate_root_item_value,
    apply_parent_or_library_filter_detailed, attach_folder_runtime_ticks, attach_tv_folder_counts,
    attach_tv_folder_metadata, attach_tv_folder_metadata_for_projection,
    collection_box_sets_with_projection, collection_child_items, collection_detail_item,
    collection_type_is_allowed, collections_requested_by_id, finalize_inline_rows,
    finalize_item_list, is_box_set_only_request, is_playlist_only_request, is_root_items_request,
    is_user_root_items_request, library_detail_item, merge_requested_items_with_virtual_entries,
    playlist_detail_item, playlist_folder_items, requested_item_positions_with_virtual_entries,
    root_browse_mode, root_items_response, selected_system_root_items,
    sort_media_rows_by_requested_ids, user_root_item_value, visible_collection_count,
};
use super::people::{
    apply_person_filters, can_page_virtual_people_in_database, find_person_item_dto_for_user,
    person_dtos_for_mixed_items, person_dtos_page_for_mixed_items,
    project_person_rows_with_user_data, projected_requested_virtual_people,
    remove_person_aspect_ratio, remove_series_runtime_ticks, requested_item_types_are_only_person,
    requested_item_types_exclude_person, should_include_people_in_mixed_items,
    should_include_requested_virtual_people, sort_projected_items, stable_numeric_id,
};
use super::projection::{
    ItemProjection, project_item_dto_with_image_options, project_items_with_image_options,
};
use super::user_data::{
    apply_user_download_policy_to_items, attach_user_data, attach_user_data_for_item_id,
    attach_user_data_to_items,
};
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{
    NONEXISTENT_MEDIA_ID, is_well_formed_media_id, parse_media_id, parse_optional_parent_id,
    resolve_media_resource_kind_cached,
};
use crate::routes::access::{
    UserAccessContext, authorized_item_path_user_id, emby_guid_format_error, emby_object_ref_error,
    item_if_accessible, parse_emby_query_user_id, policy_denied_user_name, require_admin,
    require_item_access,
};
use crate::state::{ApiState, SearchSortFlags};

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
    #[serde(alias = "isResumable", alias = "isresumable")]
    pub(super) is_resumable: Option<bool>,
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

pub(crate) fn empty_items_value() -> Value {
    json!({ "Items": [], "TotalRecordCount": 0 })
}

pub(crate) fn paged_items_value(
    items: Vec<Value>,
    total: i32,
    start_index: Option<i64>,
    limit: Option<i64>,
    enable_total_record_count: Option<bool>,
) -> Value {
    let total = crate::query::emby_paged_total_record_count(
        enable_total_record_count,
        start_index,
        limit,
        total,
        items.len(),
    );
    json!({ "Items": items, "TotalRecordCount": total })
}

impl ItemsQuery {
    fn paged_items(&self, items: Vec<Value>, total: i32) -> Value {
        paged_items_value(
            items,
            total,
            self.start_index,
            self.limit,
            self.enable_total_record_count,
        )
    }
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

fn csv_tokens(value: Option<&str>) -> impl Iterator<Item = &str> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

pub(super) fn csv_values(value: Option<&str>) -> Vec<String> {
    csv_tokens(value).map(str::to_string).collect()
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
            if !end_of_day {
                return Ok(Some(date.and_time(chrono::NaiveTime::MIN).and_utc()));
            }
            if let Some(end) = date.and_hms_micro_opt(23, 59, 59, 999_999) {
                return Ok(Some(end.and_utc()));
            }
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
    // Linlang currently persists none of these optional capabilities, so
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

fn has_item_filter(filters: Option<&str>, needle: &str) -> bool {
    csv_tokens(filters).any(|filter| filter.eq_ignore_ascii_case(needle))
}

pub(crate) fn played_filter(explicit: Option<bool>, filters: Option<&str>) -> Option<bool> {
    explicit.or_else(|| {
        if has_item_filter(filters, "IsPlayed") {
            Some(true)
        } else {
            has_item_filter(filters, "IsUnplayed").then_some(false)
        }
    })
}

pub(crate) fn favorite_filter(explicit: Option<bool>, filters: Option<&str>) -> Option<bool> {
    explicit.or_else(|| has_item_filter(filters, "IsFavorite").then_some(true))
}

pub(crate) fn resumable_filter(explicit: Option<bool>, filters: Option<&str>) -> Option<bool> {
    explicit.or_else(|| has_item_filter(filters, "IsResumable").then_some(true))
}

pub(super) fn requested_is_favorite(q: &ItemsQuery) -> Option<bool> {
    favorite_filter(q.is_favorite, q.filters.as_deref())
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

/// Intersects `include_types` with the canonical item types corresponding to
/// Emby's `MediaTypes` query parameter. Returns `true` when the intersection
/// is empty (forcing an empty query result).
fn intersect_media_types(
    include_types: &mut Vec<String>,
    media_types: Option<&str>,
    lowercase: bool,
) -> bool {
    let Some(media_type_items) = resolve_media_types_item_types(media_types) else {
        return false;
    };
    if media_type_items.is_empty() {
        return true;
    }
    if include_types.is_empty() {
        *include_types = if lowercase {
            media_type_items
                .into_iter()
                .map(|value| value.to_ascii_lowercase())
                .collect()
        } else {
            media_type_items
        };
        return false;
    }
    include_types.retain(|item_type| {
        media_type_items
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(item_type))
    });
    include_types.is_empty()
}

fn canonical_item_types(value: Option<&str>) -> Vec<String> {
    csv_tokens(value)
        .map(emby_db::repo::items::canonical_item_type)
        .collect()
}

pub(crate) fn item_type_filters(
    include: Option<&str>,
    exclude: Option<&str>,
    media_types: Option<&str>,
) -> (Vec<String>, Vec<String>, bool) {
    let mut include = canonical_item_types(include);
    let force_empty = intersect_media_types(&mut include, media_types, false);
    (include, canonical_item_types(exclude), force_empty)
}

/// Shared filter application for both `/Items` and `/Users/{user_id}/Items`.
/// Centralizes type, person, genre/GenreIds, studio/StudioIds, tag, media-type,
/// and ExcludeItemIds filtering so the two routes never drift apart.
async fn apply_shared_items_query_filters(
    state: &ApiState,
    q: &ItemsQuery,
    query: &mut ItemQuery,
    visible_libraries: &[i64],
) -> AppResult<()> {
    let (include_types, exclude_types, force_empty) = item_type_filters(
        q.include_item_types.as_deref(),
        q.exclude_item_types.as_deref(),
        q.media_types.as_deref(),
    );
    query.force_empty |= force_empty;
    if include_types.len() == 1 {
        query.item_type = include_types.into_iter().next();
    } else if !include_types.is_empty() {
        query.item_types = Some(include_types);
    }
    if !exclude_types.is_empty() {
        query.exclude_item_types = Some(exclude_types);
    }

    let exclude_tokens = csv_values(q.exclude_item_ids.as_deref());
    if !exclude_tokens.is_empty() {
        let resolved: Vec<i64> = exclude_tokens
            .iter()
            .filter_map(|token| parse_media_id(token))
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
        let parsed_ids: Vec<i64> = genre_id_tokens
            .iter()
            .filter_map(|token| parse_media_id(token))
            .collect();
        let mut resolved_names =
            emby_db::repo::taxonomy::get_genre_names_by_ids(&state.db, &parsed_ids).await?;
        if resolved_names.len() < parsed_ids.len() {
            let all_genres = emby_db::repo::taxonomy::list_values(
                &state.db,
                emby_db::repo::taxonomy::TaxonomyKind::Genres,
                &["Movie", "Series", "Season", "Episode", "Video", "Trailer"],
                visible_libraries,
                None,
                None,
                true,
                query.parental_rating_limit,
                query.policy_blocked_tags.as_deref(),
                query.policy_tag_blocking_mode_inclusive,
            )
            .await?;
            for name in all_genres {
                let numeric = stable_numeric_id(&format!("genre:{name}"));
                if parsed_ids.contains(&numeric) && !resolved_names.contains(&name) {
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
            query.parental_rating_limit,
            query.policy_blocked_tags.as_deref(),
            query.policy_tag_blocking_mode_inclusive,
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

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct BulkMediaIdsQuery {
    pub ids: Option<String>,
}

pub(crate) fn csv_media_ids(value: Option<&str>) -> AppResult<Vec<i64>> {
    csv_tokens(value)
        .map(|id| {
            parse_media_id(id)
                .ok_or_else(|| AppError::ValidationError(format!("Invalid item ID: {id}")))
        })
        .collect()
}

#[derive(Clone, Debug)]
pub(super) enum RequestedItemId {
    Resource(i64),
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
    pub(super) resources: Vec<i64>,
}

impl RequestedItemIds {
    pub(super) fn has_system_roots(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, RequestedItemId::SystemRoot(_)))
    }
}

pub(super) fn parse_requested_item_ids(value: Option<&str>) -> AppResult<RequestedItemIds> {
    let mut requested = RequestedItemIds::default();
    for id in csv_values(value) {
        if let Some(root) = SystemRootItem::from_id(&id) {
            requested.entries.push(RequestedItemId::SystemRoot(root));
        } else if let Ok(resource_id) = id.parse::<i64>() {
            requested
                .entries
                .push(RequestedItemId::Resource(resource_id));
            requested.resources.push(resource_id);
        } else {
            return Err(emby_guid_format_error());
        }
    }
    Ok(requested)
}

pub(super) fn external_list_filters_from_items_query<'a>(
    q: &'a ItemsQuery,
    resolved_query: &ItemQuery,
) -> AppResult<(
    crate::routes::external_lists::ExternalListEvalFilters<'a>,
    bool,
)> {
    let (include_item_types, exclude_item_types, force_empty) = item_type_filters(
        q.include_item_types.as_deref(),
        q.exclude_item_types.as_deref(),
        q.media_types.as_deref(),
    );
    let years = parse_item_years(q.years.as_deref())?;
    let exclude_ids: Vec<i64> = csv_values(q.exclude_item_ids.as_deref())
        .iter()
        .filter_map(|token| parse_media_id(token))
        .collect();
    let requested_ids = parse_requested_item_ids(q.ids.as_deref())?;
    let ids = (!requested_ids.entries.is_empty()).then_some(requested_ids.resources);
    Ok((
        crate::routes::external_lists::ExternalListEvalFilters {
            include_item_types,
            exclude_item_types,
            search_term: q.search_term.as_deref(),
            years,
            genres: resolved_query.genres.clone().unwrap_or_default(),
            studios: resolved_query.studios.clone().unwrap_or_default(),
            tags: resolved_query.tags.clone().unwrap_or_default(),
            exclude_tags: resolved_query.exclude_tags.clone().unwrap_or_default(),
            min_community_rating: q.min_community_rating,
            ids,
            name_starts_with: q.name_starts_with.as_deref(),
            name_starts_with_or_greater: q.name_starts_with_or_greater.as_deref(),
            name_less_than: q.name_less_than.as_deref(),
            sort_by: q.sort_by.as_deref(),
            sort_order: q.sort_order.as_deref(),
            is_played: played_filter(q.is_played, q.filters.as_deref()),
            is_favorite: requested_is_favorite(q),
            is_resumable: resumable_filter(q.is_resumable, q.filters.as_deref()),
            is_folder: requested_is_folder(q),
            exclude_ids,
            local_only: false,
            start_index: q.start_index.unwrap_or(0),
            limit: q.limit,
        },
        force_empty,
    ))
}

#[derive(Clone, Copy)]
struct ItemsQueryContext {
    visibility_user_id: Uuid,
    requested_user_id: Option<Uuid>,
    is_user_scoped: bool,
    admin_collection_bypass: bool,
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn execute_items_query(
    state: &ApiState,
    ctx: ItemsQueryContext,
    q: &ItemsQuery,
) -> AppResult<Value> {
    let recursive = q.recursive.unwrap_or(false);
    let has_user_context = ctx.is_user_scoped || ctx.requested_user_id.is_some();
    let root_mode = root_browse_mode(state, q.parent_id.as_deref()).await?;
    if let Some(root_mode) = root_mode.filter(|_| {
        if has_user_context {
            is_user_root_items_request(q, recursive)
        } else {
            is_root_items_request(q, recursive)
        }
    }) {
        return Ok(root_items_response(
            state,
            ctx.visibility_user_id,
            has_user_context,
            root_mode,
            q,
        )
        .await?
        .0);
    }
    let parent_collection = match parse_optional_parent_id(q.parent_id.as_deref())? {
        Some(id) if id != NONEXISTENT_MEDIA_ID => {
            emby_db::repo::collections::get_by_id(&state.db, id).await?
        }
        _ => None,
    };
    if parent_collection.is_none()
        && ctx.is_user_scoped
        && is_recursive_person_only_items_request(q, recursive)
    {
        return Ok(user_person_only_items(state, ctx.visibility_user_id, q)
            .await?
            .0);
    }
    let requested_item_ids = parse_requested_item_ids(q.ids.as_deref())?;
    let requested_ids = requested_item_ids.resources.clone();
    let exclude_tokens = csv_values(q.exclude_item_ids.as_deref());
    let box_set_filters = BoxSetBrowseFilters {
        is_folder: requested_is_folder(q),
        exclude_tokens: &exclude_tokens,
        name_starts_with: q.name_starts_with.as_deref(),
        name_starts_with_or_greater: q.name_starts_with_or_greater.as_deref(),
        name_less_than: q.name_less_than.as_deref(),
    };
    if parent_collection.is_none() && is_playlist_only_request(q) {
        let (items, total) = playlist_folder_items(
            state,
            ctx.visibility_user_id,
            q.start_index.unwrap_or(0),
            q.limit,
            &requested_ids,
            !requested_item_ids.entries.is_empty(),
            &exclude_tokens,
            q.search_term.as_deref(),
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            requested_is_folder(q),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        return Ok(q.paged_items(items, total));
    }
    if parent_collection.is_none() && is_box_set_only_request(q) {
        if !requested_item_ids.entries.is_empty() && requested_ids.is_empty() {
            return Ok(empty_items_value());
        }
        let (items, total) = collection_box_sets_with_projection(
            state,
            ctx.visibility_user_id,
            ctx.admin_collection_bypass,
            has_user_context && q.enable_user_data != Some(false),
            requested_is_favorite(q),
            q.start_index.unwrap_or(0),
            q.limit,
            &csv_media_ids(q.list_item_ids.as_deref())?,
            &requested_ids,
            &box_set_filters,
            q.search_term.as_deref(),
            q.sort_by.as_deref(),
            q.sort_order.as_deref(),
            ItemProjection::Browse,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        return Ok(q.paged_items(items, total));
    }
    let sort_by = q.sort_by.clone();
    let sort_order = q.sort_order.clone();
    let start_index = q.start_index.unwrap_or(0);
    let limit = q.limit;
    let search_term = q.search_term.clone();
    let requested_collections = collections_requested_by_id(state, &requested_ids).await?;
    let requested_collection_ids: Vec<i64> = requested_collections
        .iter()
        .map(|collection| collection.id)
        .collect();
    let include_requested_collections =
        !requested_collection_ids.is_empty() && collection_type_is_allowed(q);
    let requested_media_ids: Vec<i64> = requested_ids
        .iter()
        .copied()
        .filter(|id| !requested_collection_ids.contains(id))
        .collect();
    let query_requested_ids = (!requested_item_ids.entries.is_empty()).then(|| {
        if requested_media_ids.is_empty() {
            vec![NONEXISTENT_MEDIA_ID]
        } else {
            requested_media_ids.clone()
        }
    });
    let SearchSortFlags {
        enable_chinese_search,
        enable_pinyin_sort,
    } = state.search_sort_flags().await;
    let is_favorite = requested_is_favorite(q);
    let is_played = played_filter(q.is_played, q.filters.as_deref());
    let is_resumable = resumable_filter(q.is_resumable, q.filters.as_deref());
    let mut query = ItemQuery {
        sort_by: sort_by.clone(),
        sort_order: sort_order.clone(),
        start_index,
        limit,
        skip_total_count: q.enable_total_record_count == Some(false),
        // Generic /Items stays physical unless evaluated in a user browse context.
        collapse_media_versions: has_user_context,
        is_folder: requested_is_folder(q),
        has_subtitles: q.has_subtitles,
        name_contains: search_term.clone(),
        enable_chinese_search,
        enable_pinyin_sort,
        is_played,
        is_favorite,
        is_resumable,
        ids: query_requested_ids,
        ..Default::default()
    };
    apply_metadata_item_filters(q, &mut query)?;

    let access = UserAccessContext::load(state, ctx.visibility_user_id).await?;
    access.apply_to_item_query(&mut query);

    if ctx.is_user_scoped {
        query.user_id = Some(ctx.visibility_user_id);
    } else if ctx.requested_user_id.is_some() {
        query.user_id = ctx.requested_user_id;
    } else if is_played.is_some() || is_favorite.is_some() || is_resumable.is_some() {
        query.user_id = Some(ctx.visibility_user_id);
    }

    let parent_virtual_library = if parent_collection.is_none()
        && let Some(pid) = q.parent_id.as_deref()
    {
        match apply_parent_or_library_filter_detailed(state, &mut query, pid, recursive).await? {
            ParentOrLibraryOutcome::VirtualLibrary(lib, cfg) => Some((lib, cfg)),
            ParentOrLibraryOutcome::PhysicalLibrary(_) | ParentOrLibraryOutcome::None => None,
        }
    } else {
        None
    };
    apply_shared_items_query_filters(state, q, &mut query, &access.visible_library_ids).await?;
    if let Some((ref vlib, ref vcfg)) = parent_virtual_library {
        if vcfg.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList {
            if query.force_empty {
                return Ok(empty_items_value());
            }
            let (filters, force_empty) = external_list_filters_from_items_query(q, &query)?;
            if force_empty {
                return Ok(empty_items_value());
            }
            let has_search_term = q
                .search_term
                .as_deref()
                .is_some_and(|term| !term.trim().is_empty());
            let projection = if has_search_term {
                ItemProjection::Search
            } else {
                ItemProjection::Browse
            };
            let (items, total) = crate::routes::external_lists::evaluate_external_list_for_library(
                state,
                vlib.id,
                vcfg.external_list_id,
                &access,
                ctx.visibility_user_id,
                &filters,
                ItemListOptions {
                    projection,
                    fields: q.fields.as_deref(),
                    enable_images: q.enable_images,
                    enable_image_types: q.enable_image_types.as_deref(),
                    image_type_limit: q.image_type_limit,
                    enable_user_data: q.enable_user_data,
                    include_tv_counts: true,
                },
            )
            .await?;
            return Ok(q.paged_items(items, total));
        }
        let has_explicit_client_sort = q.sort_by.as_deref().is_some_and(|s| !s.trim().is_empty());
        crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
            state,
            vlib,
            vcfg,
            &access,
            Some(ctx.visibility_user_id),
            &mut query,
            has_explicit_client_sort,
        )
        .await?;
    }
    if let Some(collection) = parent_collection {
        let (items, total) = collection_child_items(
            state,
            collection,
            ctx.visibility_user_id,
            ctx.admin_collection_bypass,
            q,
            query,
        )
        .await?;
        return Ok(q.paged_items(items, total));
    }

    let include_requested_virtual_people = !requested_media_ids.is_empty()
        && should_include_requested_virtual_people(q, ctx.is_user_scoped);
    let include_requested_system_roots =
        !ctx.is_user_scoped && requested_item_ids.has_system_roots();
    if include_requested_collections
        || include_requested_virtual_people
        || include_requested_system_roots
    {
        query.start_index = 0;
        query.limit = None;
    }

    let include_people = parent_virtual_library.is_none()
        && !ctx.is_user_scoped
        && should_include_people_in_mixed_items(q, &query);
    if include_people && let Some(limit) = limit {
        query.start_index = 0;
        query.limit = Some(start_index.saturating_add(limit).max(0));
    }

    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let mut rows = result.items;
    sort_media_rows_by_requested_ids(&mut rows, &requested_ids);
    let has_search_term = query
        .name_contains
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty());
    let projection = if has_search_term {
        ItemProjection::Search
    } else {
        ItemProjection::Browse
    };
    let mut items = rows_to_list_dtos_off_thread(
        state,
        rows,
        Some(server_id),
        projection,
        q.fields.as_deref(),
    )
    .await?;
    attach_tv_folder_metadata_for_projection(
        state,
        &mut items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
    )
    .await?;
    if has_search_term {
        attach_folder_runtime_ticks(state, &mut items).await?;
    }
    if q.enable_user_data != Some(false) {
        if let Some(user_id) = query.user_id {
            attach_user_data_to_items(state, &mut items, user_id).await?;
            attach_tv_folder_counts(state, &mut items, user_id).await?;
        }
    } else {
        apply_user_download_policy_to_items(state, &mut items, ctx.visibility_user_id).await?;
    }

    if include_people {
        let include_person_user_data = q.enable_user_data != Some(false);
        let requested_count = start_index.saturating_add(limit.unwrap_or(i64::MAX)).max(0);
        let (people_dtos, people_total) =
            if can_page_virtual_people_in_database(&query) && exclude_tokens.is_empty() {
                person_dtos_page_for_mixed_items(
                    state,
                    ctx.visibility_user_id,
                    &query,
                    include_person_user_data,
                    requested_count,
                    !query.skip_total_count,
                )
                .await?
            } else {
                let people = person_dtos_for_mixed_items(
                    state,
                    ctx.visibility_user_id,
                    search_term.as_deref(),
                    &query,
                    &exclude_tokens,
                    include_person_user_data,
                )
                .await?;
                let total = people.len() as i64;
                (people, total)
            };
        let total = result.total_count + people_total;
        let combined = items.into_iter().map(|dto| (dto, projection)).chain(
            people_dtos
                .into_iter()
                .map(|dto| (dto, ItemProjection::Person)),
        );
        let mut page_items = sorted_projected_page(combined, q);
        if emby_db::repo::items::SortSpec::parse(sort_by.as_deref(), sort_order.as_deref())
            .is_primary_date_created()
        {
            remove_person_aspect_ratio(&mut page_items);
        }
        if !has_search_term {
            remove_series_runtime_ticks(&mut page_items);
        }
        return Ok(q.paged_items(page_items, total as i32));
    }

    let mut items = project_items_with_image_options(
        items,
        projection,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    if !ctx.is_user_scoped && !has_search_term {
        remove_series_runtime_ticks(&mut items);
    }
    if include_requested_virtual_people
        || include_requested_system_roots
        || include_requested_collections
    {
        let mut virtual_items = if include_requested_virtual_people {
            projected_requested_virtual_people(
                state,
                ctx.visibility_user_id,
                &requested_media_ids,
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
                state,
                &requested_item_ids.entries,
                q,
            ));
        }
        let (collections, _) = if include_requested_collections {
            collection_box_sets_with_projection(
                state,
                ctx.visibility_user_id,
                ctx.admin_collection_bypass,
                has_user_context && q.enable_user_data != Some(false),
                requested_is_favorite(q),
                0,
                None,
                &csv_media_ids(q.list_item_ids.as_deref())?,
                &requested_collection_ids,
                &box_set_filters,
                q.search_term.as_deref(),
                None,
                None,
                ItemProjection::Browse,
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
        return Ok(q.paged_items(items, total));
    }
    Ok(q.paged_items(items, result.total_count as i32))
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
    let requested_user_id = parse_emby_query_user_id(q.user_id.as_deref())?;
    if let Some(user_id) = requested_user_id
        && !auth.is_admin
        && auth.user_id != user_id
    {
        return Err(AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    let value = execute_items_query(
        &state,
        ItemsQueryContext {
            visibility_user_id: requested_user_id.unwrap_or(auth.user_id),
            requested_user_id,
            is_user_scoped: false,
            admin_collection_bypass: auth.is_admin,
        },
        &q,
    )
    .await?;
    Ok(Json(value))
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
    let access = UserAccessContext::load(&state, visibility_user_id).await?;
    let visible_libraries = access.visible_library_ids.clone();
    let rating_limit = access.parental_rating_limit;
    let policy_tags = access.policy_tags();
    let policy_inclusive = access.policy_inclusive();
    let admin_bypass = auth.is_admin && user_id.is_none();
    let favorite_scope = match q.is_favorite {
        Some(true) => "true",
        Some(false) => "false",
        None => "all",
    };
    let mut cache_tags: Vec<String> = policy_tags
        .unwrap_or_default()
        .iter()
        .map(|tag| tag.trim().to_lowercase())
        .filter(|tag| !tag.is_empty())
        .collect();
    cache_tags.sort();
    cache_tags.dedup();
    let cache_key = format!(
        "item-counts:{visibility_user_id}:admin={admin_bypass}:favorite={favorite_scope}:libraries={}:rating={:?}:tags={}:inc={policy_inclusive}",
        crate::state::hash_sorted_id_list(&visible_libraries),
        rating_limit,
        cache_tags.join(","),
    );
    let ttl = Duration::from_secs(if q.is_favorite.is_some() { 10 } else { 60 });
    // Item counts are requested by several client startup views at once. A
    // per-key lock turns a cold Redis miss into one aggregate query instead
    // of making every concurrent login scan the same visible libraries.
    let value = state
        .get_or_compute_user_media_read_json(visibility_user_id, &cache_key, ttl, || async {
            let counts = emby_db::repo::items::count_by_type_for_user_in_libraries(
                &state.db,
                None,
                Some(&visible_libraries),
                user_id,
                q.is_favorite,
                rating_limit,
                policy_tags,
                policy_inclusive,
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
            result.box_set_count += visible_collection_count(
                &state,
                visibility_user_id,
                admin_bypass,
                q.is_favorite,
                &[],
            )
            .await?;
            serde_json::to_value(result).map_err(|error| {
                AppError::InternalError(format!("Cannot encode item counts: {error}"))
            })
        })
        .await?;
    Ok(Json(value).into_response())
}

/// Catalog pages sort scope values without deduplicating or folding policy tags.
pub(crate) fn catalog_cache_key_fragment(
    access: &UserAccessContext,
    parent_id: Option<i64>,
    recursive: bool,
    include_types: Option<&[String]>,
) -> String {
    let mut types = include_types.unwrap_or_default().to_vec();
    types.sort();
    let mut tags = access.policy_tags().unwrap_or_default().to_vec();
    tags.sort();
    format!(
        "libraries={}:parent={}:recursive={recursive}:types={}:rating={:?}:tags={}:inc={}",
        crate::state::hash_sorted_id_list(&access.visible_library_ids),
        parent_id.map(|id| id.to_string()).unwrap_or_default(),
        types.join(","),
        access.parental_rating_limit,
        tags.join(","),
        access.policy_inclusive(),
    )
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
    let access = UserAccessContext::load(&state, user_id).await?;
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let recursive = q.recursive.unwrap_or(true);
    let include_types = q.include_item_types.as_deref().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
    });
    let use_pinyin_sort = state.search_sort_flags().await.enable_pinyin_sort;
    if let Some(vscope) = crate::routes::virtual_libraries::resolve_virtual_library_matched_scope(
        &state,
        parent_id,
        &access,
        user_id,
        include_types.clone(),
    )
    .await?
    {
        if vscope.effective_library_ids.is_empty()
            || vscope.allowed_lowercase_types.is_empty()
            || vscope.matched_entity_ids.is_empty()
        {
            return Ok(Json(Value::Array(Vec::new())).into_response());
        }
        let rows = emby_db::repo::taxonomy::list_name_prefixes_scoped(
            &state.db,
            &vscope.effective_library_ids,
            Some(&vscope.allowed_lowercase_types),
            None,
            recursive,
            use_pinyin_sort,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
            Some(&vscope.matched_entity_ids),
        )
        .await?;
        let items: Vec<Value> = rows
            .into_iter()
            .filter(|prefix| !prefix.is_empty())
            .map(|prefix| json!({ "Name": prefix }))
            .collect();
        return Ok(Json(Value::Array(items)).into_response());
    }
    let scope = catalog_cache_key_fragment(&access, parent_id, recursive, include_types.as_deref());
    let cache_key = format!("item-prefixes:{scope}:pinyin={use_pinyin_sort}");
    let value = state
        .get_or_compute_media_read_json(&cache_key, Duration::from_secs(60), || async {
            let rows = emby_db::repo::taxonomy::list_name_prefixes(
                &state.db,
                &access.visible_library_ids,
                include_types.as_deref(),
                parent_id,
                recursive,
                use_pinyin_sort,
                access.parental_rating_limit,
                access.policy_tags(),
                access.policy_inclusive(),
            )
            .await?;
            let items: Vec<Value> = rows
                .into_iter()
                .filter(|prefix| !prefix.is_empty())
                .map(|prefix| json!({ "Name": prefix }))
                .collect();
            Ok(Value::Array(items))
        })
        .await?;
    Ok(Json(value).into_response())
}

/// Legacy Emby exposes this route but the current reference server always
/// returns an empty JSON array, regardless of the optional query parameters.
/// It is a GET-only endpoint; non-GET methods use the normal file-not-found
/// response rather than Axum's automatic HEAD or 405 behavior.
pub(super) async fn get_search_hints(
    method: Method,
    Extension(_auth): Extension<AuthenticatedUser>,
    uri: OriginalUri,
) -> Response {
    if method == Method::GET {
        return Json(Vec::<Value>::new()).into_response();
    }
    crate::router::fallback_handler(uri, method).await
}

pub(super) async fn get_items_intros(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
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
        return Err(emby_object_ref_error());
    }

    let user_id_values = body
        .get("UserIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for user_id in user_id_values {
        Uuid::parse_str(user_id).map_err(|_| emby_guid_format_error())?;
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

pub(super) async fn require_existing_item_id(state: &ApiState, id: &str) -> AppResult<i64> {
    let item_id =
        parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id} not found")))?;
    Ok(item_id)
}

pub(super) fn parse_item_resource_id(id: &str) -> AppResult<i64> {
    parse_media_id(id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) async fn get_critic_reviews(Path(_id): Path<String>) -> AppResult<impl IntoResponse> {
    // The reference server currently treats critic reviews as an optional
    // provider result: even malformed or unknown item IDs yield this empty
    // envelope rather than an item-resolution error.
    Ok(Json(empty_items_value()))
}

pub(crate) async fn get_instant_mix(Path(id): Path<String>) -> AppResult<impl IntoResponse> {
    if !is_well_formed_media_id(&id) {
        return Err(emby_guid_format_error());
    }
    // InstantMix is empty on the reference server when no mix provider is
    // configured, including for a well-formed resource ID that does not exist.
    Ok(Json(empty_items_value()))
}

pub(super) async fn make_item_private(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    set_item_public(&state, &id, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn make_item_public(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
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

/// Sort full DTOs so fields omitted from the projection can still determine
/// order. Keep each DTO's projection alongside it until the page is selected.
pub(super) fn sorted_projected_page(
    items: impl IntoIterator<Item = (BaseItemDto, ItemProjection)>,
    q: &ItemsQuery,
) -> Vec<Value> {
    let (mut sort_values, mut slots): (Vec<_>, Vec<_>) = items
        .into_iter()
        .enumerate()
        .map(|(idx, (dto, projection))| {
            let mut value = serde_json::to_value(&dto).unwrap_or_else(|_| json!({}));
            if let Some(object) = value.as_object_mut() {
                object.insert("__sort_idx".into(), json!(idx));
            }
            (value, Some((dto, projection)))
        })
        .unzip();
    sort_projected_items(
        &mut sort_values,
        q.sort_by.as_deref(),
        q.sort_order.as_deref(),
    );
    sort_values
        .into_iter()
        .skip(q.start_index.unwrap_or(0).max(0) as usize)
        .take(q.limit.unwrap_or(i64::MAX).max(0) as usize)
        .filter_map(|value| {
            let idx = value.get("__sort_idx")?.as_u64()? as usize;
            let (dto, projection) = slots.get_mut(idx)?.take()?;
            Some(project_item_dto_with_image_options(
                dto,
                projection,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            ))
        })
        .collect()
}

pub(super) async fn user_person_only_items(
    state: &ApiState,
    user_id: Uuid,
    q: &ItemsQuery,
) -> AppResult<Json<Value>> {
    let enable_chinese_search = state.search_sort_flags().await.enable_chinese_search;
    let mut query = ItemQuery {
        user_id: Some(user_id),
        sort_by: q.sort_by.clone(),
        sort_order: q.sort_order.clone(),
        is_folder: requested_is_folder(q),
        name_contains: q.search_term.clone(),
        enable_chinese_search,
        is_played: played_filter(q.is_played, q.filters.as_deref()),
        is_favorite: requested_is_favorite(q),
        ..Default::default()
    };
    apply_metadata_item_filters(q, &mut query)?;
    let access = UserAccessContext::load(state, user_id).await?;
    access.apply_to_item_query(&mut query);
    let exclude_tokens = csv_values(q.exclude_item_ids.as_deref());
    let include_user_data = q.enable_user_data != Some(false);
    let policy = access.visibility_policy();

    if can_page_virtual_people_in_database(&query) && exclude_tokens.is_empty() {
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
                    policy,
                    None,
                    None,
                    true,
                    search_term,
                    enable_chinese_search,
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
                    policy,
                    search_term,
                    enable_chinese_search,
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
            include_user_data,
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
                        policy,
                        None,
                        None,
                        true,
                        search_term,
                        enable_chinese_search,
                    )
                    .await? as i32
                }
                None => {
                    emby_db::repo::people::count_in_libraries(
                        &state.db,
                        library_ids,
                        policy,
                        search_term,
                        enable_chinese_search,
                    )
                    .await? as i32
                }
            }
        };
        return Ok(Json(q.paged_items(items, total)));
    }

    let people_dtos = person_dtos_for_mixed_items(
        state,
        user_id,
        q.search_term.as_deref(),
        &query,
        &exclude_tokens,
        include_user_data,
    )
    .await?;
    let total = people_dtos.len() as i32;
    let people = people_dtos
        .into_iter()
        .map(|dto| (dto, ItemProjection::Person));
    let items = sorted_projected_page(people, q);
    Ok(Json(q.paged_items(items, total)))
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
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let SearchSortFlags {
        enable_pinyin_sort,
        enable_chinese_search,
    } = state.search_sort_flags().await;
    let cache_key = if state.redis.is_some()
        && !crate::routes::virtual_libraries::is_virtual_library_parent_str(
            &state,
            q.parent_id.as_deref(),
        )
        .await?
    {
        user_items_page_cache_key(user_id, &q, enable_pinyin_sort, enable_chinese_search)
    } else {
        None
    };
    let compute = || async {
        execute_items_query(
            &state,
            ItemsQueryContext {
                visibility_user_id: user_id,
                requested_user_id: Some(user_id),
                is_user_scoped: true,
                admin_collection_bypass: false,
            },
            &q,
        )
        .await
    };
    let value = match cache_key.as_deref() {
        Some(cache_key) => {
            state
                .get_or_compute_user_media_read_json(
                    user_id,
                    cache_key,
                    Duration::from_secs(30),
                    compute,
                )
                .await?
        }
        None => compute().await?,
    };
    Ok(Json(value))
}

pub(super) fn user_items_page_cache_key(
    user_id: Uuid,
    q: &ItemsQuery,
    enable_pinyin_sort: bool,
    enable_chinese_search: bool,
) -> Option<String> {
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
    let limit = q.limit?;
    if !(1..=100).contains(&limit) || q.start_index.unwrap_or_default() < 0 {
        return None;
    }
    if emby_db::repo::items::SortSpec::parse(q.sort_by.as_deref(), q.sort_order.as_deref())
        .clauses
        .iter()
        .any(|clause| matches!(clause.key, emby_db::repo::items::SortKey::Random))
    {
        return None;
    }
    let encoded = serde_json::to_vec(q).ok()?;
    Some(format!(
        "user-library-page:{user_id}:pinyin={enable_pinyin_sort}:zh={enable_chinese_search}:{}",
        hex::encode(sha2::Sha256::digest(encoded))
    ))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct UserItemDetailQuery {
    pub(super) fields: Option<String>,
}

pub(super) async fn get_user_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(detail_query): Query<UserItemDetailQuery>,
) -> AppResult<Response> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let requested_fields = detail_query
        .fields
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match id_str.as_str() {
        "1" => return Ok(Json(aggregate_root_item_value(&state, user_id).await?).into_response()),
        "2" => return Ok(Json(user_root_item_value(&state, user_id).await?).into_response()),
        _ => {}
    }
    let Some(resource_id) = parse_media_id(&id_str) else {
        if !is_well_formed_media_id(&id_str) {
            return Err(emby_guid_format_error());
        }
        return Err(AppError::NotFound(format!("Item {id_str} not found")));
    };
    let Some(kind) = resolve_media_resource_kind_cached(&state.inner, resource_id).await? else {
        if let Some(virtual_item) = crate::routes::external_lists::virtual_item_detail_json(
            &state,
            user_id,
            auth.is_admin,
            resource_id,
        )
        .await?
        {
            return Ok(Json(virtual_item).into_response());
        }
        return Err(AppError::NotFound(format!("Item {id_str} not found")));
    };
    let item_id = match kind {
        MediaResourceKind::MediaVersion => resource_id,
        MediaResourceKind::Collection => {
            let collection = collection_detail_item(&state, user_id, auth.is_admin, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(collection).into_response());
        }
        MediaResourceKind::Playlist => {
            let playlist = playlist_detail_item(&state, user_id, auth.is_admin, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(playlist).into_response());
        }
        MediaResourceKind::Library => {
            let library = library_detail_item(&state, user_id, resource_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(library).into_response());
        }
        MediaResourceKind::Person => {
            let mut dto = find_person_item_dto_for_user(&state, user_id, &id_str)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            attach_user_data(&state, &mut dto, user_id).await?;
            return Ok(Json(project_item_dto_with_image_options(
                dto,
                ItemProjection::Detail,
                requested_fields,
                None,
                None,
                None,
            ))
            .into_response());
        }
        MediaResourceKind::Genre => {
            let genre = crate::routes::taxonomy::genre_detail_item_by_id(&state, resource_id, true)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
            return Ok(Json(genre).into_response());
        }
    };
    // The shared DTO also uses this row. Carry both the global catalog epoch
    // and the user-scoped media epoch through access checks, single-flight
    // locks, and both levels of cache fills.
    let user_cache_epoch = state.user_media_read_cache_epoch(user_id);
    let cache_epoch = user_cache_epoch.0;
    let row = item_if_accessible(&state, user_id, item_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Item {id_str} not found")))?;
    let user_cache_key = match requested_fields {
        Some(fields) => format!(
            "{}:fields={}",
            user_item_detail_cache_key(item_id),
            hex::encode(sha2::Sha256::digest(fields.as_bytes()))
        ),
        None => user_item_detail_cache_key(item_id),
    };
    let local_user_cache_key = match requested_fields {
        Some(fields) => format!(
            "{}:fields={}",
            local_user_item_detail_cache_key(user_id, item_id),
            hex::encode(sha2::Sha256::digest(fields.as_bytes()))
        ),
        None => local_user_item_detail_cache_key(user_id, item_id),
    };
    if let Some(bytes) = cached_user_item_detail_bytes(
        &state,
        user_id,
        &user_cache_key,
        &local_user_cache_key,
        user_cache_epoch,
    )
    .await?
    {
        return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }
    let user_cache_lock = state.media_read_cache_lock(local_user_cache_key.clone());
    let _user_cache_lock_guard = user_cache_lock.lock().await;
    if let Some(bytes) = cached_user_item_detail_bytes(
        &state,
        user_id,
        &user_cache_key,
        &local_user_cache_key,
        user_cache_epoch,
    )
    .await?
    {
        return Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }
    let downloads_allowed = policy_denied_user_name(&state, user_id, "EnableContentDownloading")
        .await?
        .is_none();
    let payload = if requested_fields.is_none() && supports_shared_item_detail_cache(&row.r#type) {
        let mut payload = item_detail_payload(&state, cache_epoch, row).await?;
        attach_user_data_to_detail_payload(
            &state,
            &mut payload,
            user_id,
            item_id,
            downloads_allowed,
        )
        .await?;
        payload
    } else {
        // Series/Season, explicit `Fields=` requests, and other non-shared-cached
        // item types build their DTO once, attach user data + per-user TV folder
        // counts directly on the typed struct, and project to JSON in a single pass.
        let is_tv_folder = matches!(row.r#type.as_str(), "Series" | "Season");
        let mut dto =
            dto_with_playable_versions(&state, row, Some(state.config.server_id.as_str())).await?;
        attach_tv_folder_metadata(&state, std::slice::from_mut(&mut dto)).await?;
        attach_user_data_for_item_id(&state, &mut dto, user_id, item_id, downloads_allowed).await?;
        if is_tv_folder {
            attach_tv_folder_counts(&state, std::slice::from_mut(&mut dto), user_id).await?;
        }
        serde_json::to_value(project_item_dto_with_image_options(
            dto,
            ItemProjection::Detail,
            requested_fields,
            None,
            None,
            None,
        ))
        .map_err(|error| AppError::InternalError(format!("Cannot encode item detail: {error}")))?
    };
    state
        .cache_user_item_detail_json_if_current(
            user_id,
            item_id,
            &user_cache_key,
            &payload,
            ITEM_DETAIL_USER_CACHE_TTL,
            user_cache_epoch,
        )
        .await;
    let bytes =
        Bytes::from(serde_json::to_vec(&payload).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?);
    state.cache_item_detail_response_locally_for_user_if_current(
        local_user_cache_key,
        bytes.clone(),
        ITEM_DETAIL_USER_CACHE_TTL,
        user_cache_epoch,
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

async fn cached_user_item_detail_bytes(
    state: &ApiState,
    user_id: Uuid,
    user_cache_key: &str,
    local_user_cache_key: &str,
    user_cache_epoch: (u64, u64),
) -> AppResult<Option<Bytes>> {
    if let Some(bytes) = state.cached_item_detail_response_locally(local_user_cache_key) {
        return Ok(Some(bytes));
    }
    if let Some(value) = state
        .cached_user_media_read_json(user_id, user_cache_key)
        .await
    {
        let bytes = Bytes::from(serde_json::to_vec(&value).map_err(|error| {
            AppError::InternalError(format!("Cannot encode item detail: {error}"))
        })?);
        state.cache_item_detail_response_locally_for_user_if_current(
            local_user_cache_key.to_owned(),
            bytes.clone(),
            ITEM_DETAIL_USER_CACHE_TTL,
            user_cache_epoch,
        );
        return Ok(Some(bytes));
    }
    Ok(None)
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

#[allow(clippy::too_many_arguments)]
async fn configure_latest_virtual_library_query(
    state: &ApiState,
    library: &emby_db::models::LibraryRow,
    config: &emby_core::virtual_library::VirtualLibraryConfig,
    access: &UserAccessContext,
    user_id: Uuid,
    include_item_types: Option<&str>,
    group_items: bool,
    query: &mut ItemQuery,
) -> AppResult<()> {
    let mapped_types: Vec<String> = canonical_item_types(include_item_types)
        .into_iter()
        .map(|item_type| {
            if group_items && item_type == "Episode" {
                "Series".into()
            } else {
                item_type
            }
        })
        .collect();
    if mapped_types.len() == 1 {
        query.item_type = mapped_types.into_iter().next();
    } else if !mapped_types.is_empty() {
        query.item_types = Some(mapped_types);
    }
    crate::routes::virtual_libraries::apply_virtual_library_to_item_query(
        state,
        library,
        config,
        access,
        Some(user_id),
        query,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
fn configure_latest_physical_query(
    library_type: Option<&str>,
    parent_media_type: Option<&str>,
    parent_media_series_id: Option<i64>,
    parent_media_id: Option<i64>,
    include_item_types: Option<&str>,
    group_items: bool,
    query: &mut ItemQuery,
) -> bool {
    let requested_types = csv_values(include_item_types);
    let item_parent_scope = matches!(parent_media_type, Some("Series" | "Season"));
    let item_types = latest_item_types(
        library_type,
        item_parent_scope,
        &requested_types,
        group_items,
    );
    if item_types.is_empty() {
        return false;
    }
    if item_types.iter().any(|item_type| item_type == "Series") {
        query.sort_by = Some("DateLastContentAdded,DateCreated".into());
    }
    if item_types.len() == 1 {
        query.item_type = item_types.into_iter().next();
    } else if !item_types.is_empty() {
        query.item_types = Some(item_types);
    }
    match (parent_media_type, parent_media_id) {
        (Some("Series"), Some(series_id)) if group_items => {
            query.ids = Some(vec![series_id]);
        }
        (Some("Series"), Some(series_id)) => {
            query.series_id = Some(series_id);
        }
        (Some("Season"), Some(_season_id)) if group_items => {
            let Some(series_id) = parent_media_series_id else {
                return false;
            };
            query.ids = Some(vec![series_id]);
        }
        (Some("Season"), Some(season_id)) => {
            query.parent_id = Some(season_id);
        }
        _ => {}
    }
    true
}

async fn latest_external_list_items(
    state: &ApiState,
    library_id: i64,
    external_list_id: Option<i64>,
    access: &UserAccessContext,
    user_id: Uuid,
    q: &LatestQuery,
    group_items: bool,
) -> AppResult<Vec<Value>> {
    let mapped_types: Vec<String> = canonical_item_types(q.include_item_types.as_deref())
        .into_iter()
        .map(|item_type| {
            if group_items && item_type == "Episode" {
                "Series".into()
            } else {
                item_type
            }
        })
        .collect();
    let filters = crate::routes::external_lists::ExternalListEvalFilters {
        include_item_types: mapped_types,
        is_played: q.is_played,
        start_index: 0,
        limit: q.limit,
        ..Default::default()
    };
    let (items, _) = crate::routes::external_lists::evaluate_external_list_for_library(
        state,
        library_id,
        external_list_id,
        access,
        user_id,
        &filters,
        ItemListOptions {
            projection: ItemProjection::Latest,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: true,
        },
    )
    .await?;
    Ok(items)
}

pub(super) async fn get_latest_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<LatestQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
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
    let access = UserAccessContext::load(&state, user_id).await?;
    access.apply_to_item_query(&mut query);
    let mut library_type = None;
    let mut virtual_library = None;
    let mut parent_media_type = None;
    let mut parent_media_series_id = None;
    let mut parent_media_id = None;
    if let Some(parent_id) = parse_optional_parent_id(q.parent_id.as_deref())? {
        if let Some(library) = emby_db::repo::libraries::get_by_id(&state.db, parent_id).await? {
            if let Some(config) = library.virtual_library_config() {
                virtual_library = Some((library, config));
            } else {
                library_type = Some(library.r#type);
                query.library_id = Some(parent_id);
            }
        } else if let Some(parent) = emby_db::repo::items::get_by_id(&state.db, parent_id).await? {
            parent_media_type = Some(parent.r#type);
            parent_media_series_id = parent.series_id;
            parent_media_id = Some(parent_id);
        } else {
            query.parent_id = Some(parent_id);
        }
    }
    let group_items = q.group_items.unwrap_or(true);
    let is_virtual = virtual_library.is_some();
    if let Some((ref vlib, ref vcfg)) = virtual_library {
        if vcfg.mode == emby_core::virtual_library::VirtualLibraryMode::ExternalList {
            let items = latest_external_list_items(
                &state,
                vlib.id,
                vcfg.external_list_id,
                &access,
                user_id,
                &q,
                group_items,
            )
            .await?;
            return Ok(Json(items).into_response());
        }
        configure_latest_virtual_library_query(
            &state,
            vlib,
            vcfg,
            &access,
            user_id,
            q.include_item_types.as_deref(),
            group_items,
            &mut query,
        )
        .await?;
    } else if !configure_latest_physical_query(
        library_type.as_deref(),
        parent_media_type.as_deref(),
        parent_media_series_id,
        parent_media_id,
        q.include_item_types.as_deref(),
        group_items,
        &mut query,
    ) {
        return Ok(Json(Vec::<Value>::new()).into_response());
    }
    // This projection is static only when the caller explicitly suppresses
    // UserData, does not filter by watched state, and is not evaluating a
    // dynamic virtual library.
    let cache_key = if !is_virtual && q.enable_user_data == Some(false) && q.is_played.is_none() {
        let mut library_ids = access.visible_library_ids;
        library_ids.sort_unstable();
        let query_bytes = serde_json::to_vec(&q).map_err(|error| {
            AppError::InternalError(format!("Cannot encode latest-items cache key: {error}"))
        })?;
        let mut digest = sha2::Sha256::new();
        digest.update(query_bytes);
        for id in library_ids {
            digest.update(id.to_le_bytes());
        }
        Some(format!(
            "latest-items:{user_id}:{}",
            hex::encode(digest.finalize())
        ))
    } else {
        None
    };
    let compute = || async {
        let result = emby_db::repo::items::query_items(&state.db, &query).await?;
        let server_id = state.config.server_id.as_str();
        let items = rows_to_list_dtos_off_thread(
            &state,
            result.items,
            Some(server_id),
            ItemProjection::Latest,
            q.fields.as_deref(),
        )
        .await?;
        let items = finalize_item_list(
            &state,
            items,
            user_id,
            ItemListOptions {
                projection: ItemProjection::Latest,
                fields: q.fields.as_deref(),
                enable_images: q.enable_images,
                enable_image_types: q.enable_image_types.as_deref(),
                image_type_limit: q.image_type_limit,
                enable_user_data: q.enable_user_data,
                include_tv_counts: true,
            },
        )
        .await?;
        serde_json::to_value(items).map_err(|error| {
            AppError::InternalError(format!("Cannot encode latest items: {error}"))
        })
    };
    let value = match cache_key.as_deref() {
        Some(cache_key) => {
            state
                .get_or_compute_user_media_read_json(
                    user_id,
                    cache_key,
                    Duration::from_secs(30),
                    compute,
                )
                .await?
        }
        None => compute().await?,
    };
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

pub(crate) struct ResumePage<'a> {
    pub library_ids: &'a [i64],
    pub parent_id: Option<i64>,
    pub include_types: Option<&'a [String]>,
    pub start: i64,
    pub limit: i64,
    pub enable_total_record_count: Option<bool>,
}

pub(crate) async fn resume_item_page(
    state: &ApiState,
    user_id: Uuid,
    access: &UserAccessContext,
    page: ResumePage<'_>,
) -> AppResult<(Vec<emby_db::models::MediaItemRow>, i32)> {
    let total = if page.enable_total_record_count == Some(false) {
        0
    } else {
        emby_db::repo::playstate::count_resume_items(
            &state.db,
            user_id,
            page.library_ids,
            page.parent_id,
            page.include_types,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await? as i32
    };
    let rows = emby_db::repo::playstate::get_resume_item_page(
        &state.db,
        user_id,
        page.library_ids,
        page.parent_id,
        page.include_types,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        page.start,
        page.limit,
    )
    .await?;
    Ok((rows, total))
}

pub(super) async fn get_resume_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(user_id_str): Path<String>,
    Query(q): Query<ItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = authorized_item_path_user_id(&auth, &user_id_str)?;
    let start = q.start_index.unwrap_or(0).max(0);
    let take = q.limit.unwrap_or(i64::MAX).max(0);
    let parent_id = parse_optional_parent_id(q.parent_id.as_deref())?;
    let mut include_types: Vec<String> = csv_values(q.include_item_types.as_deref())
        .into_iter()
        .map(|value| value.to_ascii_lowercase())
        .collect();
    if intersect_media_types(&mut include_types, q.media_types.as_deref(), true) {
        return Ok(Json(empty_items_value()));
    }
    let include_types_opt = (!include_types.is_empty()).then_some(include_types);
    let access = UserAccessContext::load(&state, user_id).await?;
    let (ordered_rows, total) = resume_item_page(
        &state,
        user_id,
        &access,
        ResumePage {
            library_ids: &access.visible_library_ids,
            parent_id,
            include_types: include_types_opt.as_deref(),
            start,
            limit: take,
            enable_total_record_count: q.enable_total_record_count,
        },
    )
    .await?;
    let items = finalize_inline_rows(
        &state,
        ordered_rows,
        user_id,
        ItemListOptions {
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

async fn get_child_items_by_type(
    state: &ApiState,
    auth: &AuthenticatedUser,
    user_id_str: &str,
    id_str: &str,
    item_type: &str,
) -> AppResult<Json<Vec<BaseItemDto>>> {
    let user_id = authorized_item_path_user_id(auth, user_id_str)?;
    let item_id = parse_item_resource_id(id_str)?;
    require_item_access(state, user_id, item_id).await?;
    let access = UserAccessContext::load(state, user_id).await?;
    let mut query = ItemQuery {
        parent_id: Some(item_id),
        item_type: Some(item_type.into()),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    query.library_ids = None;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let items: Vec<BaseItemDto> = result
        .items
        .into_iter()
        .map(|row| row_to_dto_with_server_id(row, Some(server_id)))
        .collect();
    Ok(Json(items))
}

pub(super) async fn get_local_trailers(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    get_child_items_by_type(&state, &auth, &user_id_str, &id_str, "Trailer").await
}

pub(super) async fn get_special_features(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    get_child_items_by_type(&state, &auth, &user_id_str, &id_str, "Clip").await
}

pub(super) async fn get_intros(
    Extension(_auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    if Uuid::parse_str(&user_id_str).is_err() || !is_well_formed_media_id(&id_str) {
        return Err(emby_guid_format_error());
    }
    Ok(Json(empty_items_value()))
}
