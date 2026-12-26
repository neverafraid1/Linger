//! Item listing, search hints, counts, prefixes, Latest, Resume, item detail, and misc item reads.

mod filters;
pub(crate) use filters::*;
mod detail;
pub(in crate::routes::items) use detail::*;
mod latest;
pub(crate) use latest::*;
mod resume;
pub(crate) use resume::*;

use axum::{
    Json,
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
    BoxSetBrowseFilters, BoxSetParentScope, ItemListOptions, aggregate_root_item_value,
    attach_counts_with_access, attach_folder_runtime_ticks, attach_tv_folder_metadata,
    attach_tv_folder_metadata_for_projection, collection_box_sets_with_projection,
    collection_child_items, collection_detail_item, collection_type_is_allowed,
    collections_requested_by_id, is_box_set_only_request, is_playlist_only_request,
    is_root_items_request, is_user_root_items_request, library_detail_item,
    merge_requested_items_with_virtual_entries, playlist_detail_item, playlist_folder_items,
    requested_item_positions_with_virtual_entries, root_items_response, selected_system_root_items,
    sort_media_rows_by_requested_ids, user_root_item_value, visible_collection_count,
};
use super::parent::{
    ResolvedParent, apply_parent_or_library_filter_detailed, resolve_box_set_parent_scope,
    resolve_boxsets_library_parent, root_browse_mode,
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
use super::user_data::{attach_user_data, attach_user_data_for_item_id};
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{
    NONEXISTENT_MEDIA_ID, is_well_formed_media_id, parse_media_id, parse_optional_parent_id,
    resolve_media_resource_kind_cached,
};
use crate::routes::access::{
    UserAccessContext, authorized_item_path_user_id, emby_guid_format_error, emby_object_ref_error,
    parse_emby_query_user_id, require_admin, require_item_access,
    require_item_row_access_with_context,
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

#[derive(Clone, Copy)]
struct ItemsQueryContext {
    visibility_user_id: Uuid,
    requested_user_id: Option<Uuid>,
    is_user_scoped: bool,
    admin_collection_bypass: bool,
}

async fn try_execute_box_set_items_query(
    state: &ApiState,
    ctx: ItemsQueryContext,
    parent: &ResolvedParent<'_>,
    q: &ItemsQuery,
    requested_item_ids: &RequestedItemIds,
    exclude_tokens: &[String],
) -> AppResult<Option<Value>> {
    let has_user_context = ctx.is_user_scoped || ctx.requested_user_id.is_some();
    let requested_ids = requested_item_ids.resources.as_slice();
    let parent_is_boxsets =
        resolve_boxsets_library_parent(state, parent, ctx.visibility_user_id).await?;
    let is_boxset_only = is_box_set_only_request(q);
    if parent_is_boxsets.is_none() && !is_boxset_only {
        return Ok(None);
    }
    if parent_is_boxsets == Some(false) {
        return Ok(Some(empty_items_value()));
    }
    let has_explicit_media_types = q
        .media_types
        .as_deref()
        .is_some_and(|mt| !mt.trim().is_empty());
    let (include_types, exclude_types, force_empty) = item_type_filters(
        q.include_item_types.as_deref(),
        q.exclude_item_types.as_deref(),
        q.media_types.as_deref(),
    );
    // Real Emby ignores generic `IncludeItemTypes=Movie` / `Movie,Series`
    // filters when browsing the dedicated `CollectionType == "boxsets"` user
    // view library (verified against Emby 4.10.3.0), while still honoring
    // `ExcludeItemTypes=BoxSet`, `MediaTypes=Video`, and `IsFolder=false`.
    let include_allows_boxset = parent_is_boxsets == Some(true)
        || include_types.is_empty()
        || include_types.iter().any(|t| t == "BoxSet");
    let boxset_allowed = !force_empty
        && !has_explicit_media_types
        && include_allows_boxset
        && !exclude_types.iter().any(|t| t == "BoxSet");
    if !boxset_allowed || (!requested_item_ids.entries.is_empty() && requested_ids.is_empty()) {
        return Ok(Some(empty_items_value()));
    }
    let (scoped_library_ids, scoped_entity_ids) = if parent_is_boxsets == Some(true) {
        (None, None)
    } else {
        match resolve_box_set_parent_scope(state, parent, ctx.visibility_user_id).await? {
            BoxSetParentScope::AllVisible => (None, None),
            BoxSetParentScope::Libraries(ids) => (Some(ids), None),
            BoxSetParentScope::VirtualLibrary {
                library_ids,
                entity_ids,
            } => {
                if entity_ids.is_empty() {
                    return Ok(Some(empty_items_value()));
                }
                (Some(library_ids), Some(entity_ids))
            }
            BoxSetParentScope::Empty => return Ok(Some(empty_items_value())),
        }
    };
    let filters = BoxSetBrowseFilters {
        is_folder: requested_is_folder(q),
        exclude_tokens,
        name_starts_with: q.name_starts_with.as_deref(),
        name_starts_with_or_greater: q.name_starts_with_or_greater.as_deref(),
        name_less_than: q.name_less_than.as_deref(),
        scope_library_ids: scoped_library_ids.as_deref(),
        scope_entity_ids: scoped_entity_ids.as_deref(),
    };
    let (items, total) = collection_box_sets_with_projection(
        state,
        ctx.visibility_user_id,
        ctx.admin_collection_bypass,
        has_user_context && q.enable_user_data != Some(false),
        requested_is_favorite(q),
        q.start_index.unwrap_or(0),
        q.limit,
        &csv_media_ids(q.list_item_ids.as_deref())?,
        requested_ids,
        &filters,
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
    Ok(Some(q.paged_items(items, total)))
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn execute_items_query(
    state: &ApiState,
    ctx: ItemsQueryContext,
    parent: &ResolvedParent<'_>,
    q: &ItemsQuery,
) -> AppResult<Value> {
    let recursive = q.recursive.unwrap_or(false);
    let has_user_context = ctx.is_user_scoped || ctx.requested_user_id.is_some();
    let root_mode = root_browse_mode(state, parent).await?;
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
    let parent_collection = parent.collection(state).await?;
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
        scope_library_ids: None,
        scope_entity_ids: None,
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
    if parent_collection.is_none()
        && let Some(box_sets) = try_execute_box_set_items_query(
            state,
            ctx,
            parent,
            q,
            &requested_item_ids,
            &exclude_tokens,
        )
        .await?
    {
        return Ok(box_sets);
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

    let parent_virtual_library = if parent_collection.is_none() {
        apply_parent_or_library_filter_detailed(state, &mut query, parent, recursive)
            .await?
            .and_then(|(lib, config)| config.map(|config| (lib, config)))
    } else {
        None
    };
    apply_shared_items_query_filters(state, q, &mut query, &access.visible_library_ids).await?;
    if let Some((vlib, vcfg)) = parent_virtual_library {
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
            &collection,
            &access,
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

    let has_search_term = query
        .name_contains
        .as_deref()
        .is_some_and(|term| !term.trim().is_empty());
    let projection = if has_search_term {
        ItemProjection::Search
    } else {
        ItemProjection::Browse
    };
    query.lite_projection =
        crate::routes::items::can_use_lite_projection_for(projection, q.fields.as_deref());

    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let server_id = state.config.server_id.as_str();
    let mut rows = result.items;
    sort_media_rows_by_requested_ids(&mut rows, &requested_ids);
    let mut items = rows_to_list_dtos_off_thread(
        state,
        rows,
        Some(server_id),
        projection,
        q.fields.as_deref(),
    )
    .await?;
    if q.enable_user_data != Some(false)
        && let Some(user_id) = query.user_id
    {
        let targets = super::hierarchy::ListEnrichmentTargets::from_items(&items, true);
        let ((), preloaded) = tokio::try_join!(
            attach_tv_folder_metadata_for_projection(
                state,
                &mut items,
                projection,
                q.fields.as_deref(),
                q.enable_images,
            ),
            targets.preload(state, user_id, Some(&access)),
        )?;
        if has_search_term {
            attach_folder_runtime_ticks(state, &mut items).await?;
        }
        super::user_data::attach_user_data_with_access(
            state,
            &mut items,
            user_id,
            access.can_download,
            Some(&preloaded),
        )
        .await?;
        super::hierarchy::attach_counts_with_access(
            state,
            &mut items,
            user_id,
            Some(&access),
            Some(&preloaded),
        )
        .await?;
    } else {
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
        if !access.can_download {
            for item in &mut items {
                item.can_download = Some(false);
            }
        }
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
            admin_collection_bypass: auth.is_admin && requested_user_id.is_none(),
        },
        &ResolvedParent::new(q.parent_id.as_deref()),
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
    let cache_key = if state.redis.is_some() {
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
        format!(
            "item-counts:{visibility_user_id}:admin={admin_bypass}:favorite={favorite_scope}:libraries={}:rating={:?}:tags={}:inc={policy_inclusive}",
            crate::state::hash_sorted_id_list(&visible_libraries),
            rating_limit,
            cache_tags.join(","),
        )
    } else {
        String::new()
    };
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
    let cache_key = || {
        let scope =
            catalog_cache_key_fragment(&access, parent_id, recursive, include_types.as_deref());
        format!("item-prefixes:{scope}:pinyin={use_pinyin_sort}")
    };
    let value = state
        .get_or_compute_media_read_json(cache_key, Duration::from_secs(60), || async {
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
    let mut sort_values: Vec<_> = items
        .into_iter()
        .map(|(dto, projection)| {
            (
                serde_json::to_value(dto).unwrap_or_else(|_| json!({})),
                projection,
            )
        })
        .collect();
    sort_projected_items(
        &mut sort_values,
        q.sort_by.as_deref(),
        q.sort_order.as_deref(),
    );
    let page = sort_values
        .into_iter()
        .skip(q.start_index.unwrap_or(0).max(0) as usize)
        .take(q.limit.unwrap_or(i64::MAX).max(0) as usize);
    super::projection::project_values(
        page,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    )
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
        let filter =
            query
                .is_favorite
                .map(|is_favorite| emby_db::repo::people::PeopleFavoriteFilter {
                    user_id,
                    is_favorite,
                    include_item_types: None,
                    parent_id: None,
                    recursive: true,
                    entity_ids: None,
                });
        let (rows, total) = emby_db::repo::people::people_page(
            &state.db,
            library_ids,
            policy,
            filter.as_ref(),
            search_term,
            enable_chinese_search,
            sort_by_date_created,
            descending,
            false,
            start,
            take,
            q.enable_total_record_count != Some(false),
        )
        .await?;
        let items = project_person_rows_with_user_data(
            state,
            user_id,
            rows,
            query.is_favorite,
            include_user_data,
            q.fields.as_deref(),
            q.enable_images,
            q.enable_image_types.as_deref(),
            q.image_type_limit,
        )
        .await?;
        let total = total as i32;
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
    let parent = ResolvedParent::new(q.parent_id.as_deref());
    let mut cache_key = if state.redis.is_some() {
        let flags = state.search_sort_flags().await;
        user_items_page_cache_key(
            user_id,
            &q,
            flags.enable_pinyin_sort,
            flags.enable_chinese_search,
        )
    } else {
        None
    };
    if cache_key.is_some() && matches!(parent.library(&state).await, Ok(Some((_, Some(_))))) {
        cache_key = None;
    }
    let compute = || async {
        execute_items_query(
            &state,
            ItemsQueryContext {
                visibility_user_id: user_id,
                requested_user_id: Some(user_id),
                is_user_scoped: true,
                admin_collection_bypass: false,
            },
            &parent,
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
        .map(|row| {
            let mut dto = row_to_dto_with_server_id(row, Some(server_id));
            if !access.can_download {
                dto.can_download = Some(false);
            }
            dto
        })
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
