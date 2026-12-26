//! TV folder counts/metadata, root library browsing, collections, playlists, and NextUp.

mod tv_metadata;
pub use tv_metadata::*;
mod roots;
pub(in crate::routes::items) use roots::*;
mod boxsets;
pub(in crate::routes::items) use boxsets::*;
mod next_up;
pub use next_up::*;

use axum::{
    Json,
    extract::{Extension, Path, State},
    response::IntoResponse,
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::items::ItemQuery;
use emby_dto::base_item::{BaseItemDto, BaseItemPerson};
use serde_json::{Map, Value, json};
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
    ItemsQuery, RequestedItemId, SystemRootItem, csv_values,
    external_list_filters_from_items_query, requested_is_folder, root_total_record_count,
};
use super::user_data::{apply_user_download_policy_to_items, default_user_data_with_favorite};
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::routes::access::{UserAccessContext, authorized_item_path_user_id, visible_library_ids};
use crate::routes::images::library_primary_image_tags;
use crate::routes::library::{emby_date, load_visible_libraries};
use crate::state::{ApiState, SearchSortFlags};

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

/// DTO keys whose values depend on the 10 wide JSONB columns omitted by
/// `emby_db::repo::items::SELECT_COLS_LITE`.
const LITE_OMITTED_KEYS: &[&str] = &[
    "People",
    "MediaSources",
    "MediaStreams",
    "Chapters",
    "ExternalUrls",
    "RemoteTrailers",
    "Genres",
    "GenreItems",
    "Studios",
    "Tags",
    "TagItems",
    "LockedFields",
    "Bitrate",
    "RealFrameRate",
    "HasSubtitles",
    "MediaSourceCount",
    "MimeType",
];

/// Returns `true` when `projection` + `fields` cannot expose any DTO field
/// derived from the wide JSONB columns omitted by `SELECT_COLS_LITE` across
/// catalog/media item types.
pub(crate) fn can_use_lite_projection_for(
    projection: ItemProjection,
    fields: Option<&str>,
) -> bool {
    const CHECKED_TYPES: &[&str] = &["Movie", "Series", "Season", "Episode", "Video", "Trailer"];
    CHECKED_TYPES.iter().all(|item_type| {
        let allowed = projection_keys(projection, fields, item_type, true);
        !LITE_OMITTED_KEYS.iter().any(|key| allowed.contains(key))
    })
}

pub(crate) struct ListUserData {
    pub user_data: HashMap<i64, emby_db::models::UserItemDataRow>,
    pub tv_counts: HashMap<i64, emby_db::repo::items::TvFolderCountRow>,
}

pub(crate) struct ListEnrichmentTargets {
    media_ids: Vec<i64>,
    series_ids: Vec<i64>,
    season_ids: Vec<i64>,
    include_tv_counts: bool,
}

impl ListEnrichmentTargets {
    pub(crate) fn from_items(items: &[BaseItemDto], include_tv_counts: bool) -> Self {
        let mut media_ids = Vec::with_capacity(items.len());
        let mut series_ids = Vec::new();
        let mut season_ids = Vec::new();
        for item in items {
            let Some(id) = item.id.as_deref().and_then(parse_media_id) else {
                continue;
            };
            media_ids.push(id);
            if include_tv_counts {
                match item.item_type.as_deref() {
                    Some("Series") => series_ids.push(id),
                    Some("Season") => season_ids.push(id),
                    _ => {}
                }
            }
        }
        media_ids.sort_unstable();
        media_ids.dedup();
        series_ids.sort_unstable();
        series_ids.dedup();
        season_ids.sort_unstable();
        season_ids.dedup();
        Self {
            media_ids,
            series_ids,
            season_ids,
            include_tv_counts,
        }
    }

    pub(crate) async fn preload(
        self,
        state: &ApiState,
        user_id: Uuid,
        access: Option<&UserAccessContext>,
    ) -> AppResult<ListUserData> {
        let need_counts =
            self.include_tv_counts && (!self.series_ids.is_empty() || !self.season_ids.is_empty());
        let loaded_access;
        let resolved_access = if need_counts {
            Some(match access {
                Some(access) => access,
                None => {
                    loaded_access = UserAccessContext::load(state, user_id).await?;
                    &loaded_access
                }
            })
        } else {
            access
        };
        let (user_data, tv_counts) = tokio::try_join!(
            async {
                if self.media_ids.is_empty() {
                    Ok(HashMap::new())
                } else {
                    emby_db::repo::playstate::get_for_user_and_ids(
                        &state.db,
                        user_id,
                        &self.media_ids,
                    )
                    .await
                }
            },
            async {
                if let Some(acc) = resolved_access.filter(|_| need_counts) {
                    emby_db::repo::items::get_tv_folder_counts(
                        &state.db,
                        &self.series_ids,
                        &self.season_ids,
                        user_id,
                        acc.visibility_policy(),
                    )
                    .await
                } else {
                    Ok(HashMap::new())
                }
            },
        )?;
        Ok(ListUserData {
            user_data,
            tv_counts,
        })
    }
}

impl<'a> ItemListOptions<'a> {
    /// Returns `true` when the projected response across media item types does
    /// not expose any column omitted by `emby_db::repo::items::SELECT_COLS_LITE`.
    pub(crate) fn can_use_lite_projection(&self) -> bool {
        can_use_lite_projection_for(self.projection, self.fields)
    }

    /// Returns `true` when the projected `Episode` response does not expose any
    /// column omitted by `emby_db::repo::items::SELECT_COLS_EPISODE_LITE`.
    pub(crate) fn can_use_episode_lite_projection(&self) -> bool {
        let allowed = projection_keys(self.projection, self.fields, "Episode", true);
        !LITE_OMITTED_KEYS.iter().any(|key| allowed.contains(key))
    }

    /// Converts media item rows into projected Emby JSON values, offloading
    /// large pages off Tokio worker threads and reusing a preloaded parent
    /// `Series` row to avoid redundant database lookups.
    pub(crate) async fn finalize_rows(
        self,
        state: &ApiState,
        rows: Vec<emby_db::models::MediaItemRow>,
        user_id: Uuid,
        preloaded_series: Option<&emby_db::models::MediaItemRow>,
        access: &UserAccessContext,
        preloaded: Option<&ListUserData>,
    ) -> AppResult<Vec<Value>> {
        let items = rows_to_list_dtos_off_thread(
            state,
            rows,
            Some(state.config.server_id.as_str()),
            self.projection,
            self.fields,
        )
        .await?;
        finalize_item_list_with_parent_series(
            state,
            items,
            user_id,
            self,
            preloaded_series,
            Some(access),
            preloaded,
        )
        .await
    }
}

/// Unified list-finalization pipeline: enriches TV folder metadata and parent
/// Series artwork, attaches per-user `UserData` (or download policy), and
/// projects to the requested Emby wire shape.
pub async fn finalize_item_list(
    state: &ApiState,
    items: Vec<BaseItemDto>,
    user_id: Uuid,
    options: ItemListOptions<'_>,
) -> AppResult<Vec<Value>> {
    finalize_item_list_with_parent_series(state, items, user_id, options, None, None, None).await
}

async fn finalize_item_list_with_parent_series(
    state: &ApiState,
    mut items: Vec<BaseItemDto>,
    user_id: Uuid,
    options: ItemListOptions<'_>,
    preloaded_series: Option<&emby_db::models::MediaItemRow>,
    access: Option<&UserAccessContext>,
    preloaded: Option<&ListUserData>,
) -> AppResult<Vec<Value>> {
    if options.enable_user_data != Some(false) {
        let fresh_preloaded;
        let effective_preloaded = if let Some(preloaded) = preloaded {
            attach_tv_folder_metadata_for_projection_with_parent_series(
                state,
                &mut items,
                options.projection,
                options.fields,
                options.enable_images,
                preloaded_series,
            )
            .await?;
            preloaded
        } else {
            let targets = ListEnrichmentTargets::from_items(&items, options.include_tv_counts);
            let ((), loaded) = tokio::try_join!(
                attach_tv_folder_metadata_for_projection_with_parent_series(
                    state,
                    &mut items,
                    options.projection,
                    options.fields,
                    options.enable_images,
                    preloaded_series,
                ),
                targets.preload(state, user_id, access),
            )?;
            fresh_preloaded = loaded;
            &fresh_preloaded
        };
        if let Some(access) = access {
            super::user_data::attach_user_data_with_access(
                state,
                &mut items,
                user_id,
                access.can_download,
                Some(effective_preloaded),
            )
            .await?;
        } else {
            let downloads_allowed =
                crate::routes::access::policy_allows(state, user_id, "EnableContentDownloading")
                    .await?;
            super::user_data::attach_user_data_with_access(
                state,
                &mut items,
                user_id,
                downloads_allowed,
                Some(effective_preloaded),
            )
            .await?;
        }
        if options.include_tv_counts {
            attach_counts_with_access(
                state,
                &mut items,
                user_id,
                access,
                Some(effective_preloaded),
            )
            .await?;
        }
    } else {
        attach_tv_folder_metadata_for_projection_with_parent_series(
            state,
            &mut items,
            options.projection,
            options.fields,
            options.enable_images,
            preloaded_series,
        )
        .await?;
        if let Some(access) = access {
            for item in &mut items {
                super::user_data::apply_download_capability(item, access.can_download);
            }
        } else {
            apply_user_download_policy_to_items(state, &mut items, user_id).await?;
        }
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

pub(super) fn apply_library_item_type(query: &mut ItemQuery, library_type: &str, recursive: bool) {
    match (library_type, recursive) {
        ("movies", false) => query.item_type = Some("Movie".into()),
        ("tvshows", false) => query.item_type = Some("Series".into()),
        _ => {}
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
    requested_ids: &[i64],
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
    let SearchSortFlags {
        enable_chinese_search,
        enable_pinyin_sort,
    } = state.search_sort_flags().await;
    let search_term = search_term.map(str::trim).filter(|term| !term.is_empty());
    let mut rows = emby_db::repo::playlists::get_by_user(&state.db, owner_user_id).await?;
    rows.retain(|row| {
        let id_str = row.id.to_string();
        let not_excluded =
            excluded_tokens.is_empty() || !excluded_tokens.iter().any(|tok| tok == &id_str);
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
    let sort_keys: HashMap<i64, String> = rows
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
            json!({
                "Name": row.name,
                "ServerId": state.config.server_id,
                "Id": row.id.to_string(),
                "IsFolder": true,
                "Type": "Playlist",
                "ImageTags": {},
                "BackdropImageTags": [],
            })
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
    requested_ids: &[i64],
) -> AppResult<Vec<emby_db::models::CollectionRow>> {
    if requested_ids.is_empty() {
        return Ok(Vec::new());
    }

    let collections: HashMap<i64, emby_db::models::CollectionRow> =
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

pub(super) fn requested_resource_positions(requested_ids: &[i64]) -> HashMap<i64, usize> {
    let mut positions = HashMap::with_capacity(requested_ids.len());
    for (position, id) in requested_ids.iter().enumerate() {
        positions.entry(*id).or_insert(position);
    }
    positions
}

pub(crate) fn sort_media_rows_by_requested_ids(
    rows: &mut [emby_db::models::MediaItemRow],
    requested_ids: &[i64],
) {
    if requested_ids.is_empty() {
        return;
    }
    let positions = requested_resource_positions(requested_ids);
    rows.sort_by_key(|row| positions.get(&row.id).copied().unwrap_or(usize::MAX));
}

pub(super) fn requested_item_positions_with_virtual_entries(
    requested_ids: &[RequestedItemId],
    virtual_items: &[Value],
) -> HashMap<String, usize> {
    let virtual_ids: HashSet<&str> = virtual_items
        .iter()
        .filter_map(|item| item.get("Id").and_then(Value::as_str))
        .collect();
    let mut positions = HashMap::new();
    for (position, requested_id) in requested_ids.iter().enumerate() {
        match requested_id {
            RequestedItemId::Resource(id) => {
                positions.entry(id.to_string()).or_insert(position);
            }
            RequestedItemId::SystemRoot(root) if virtual_ids.contains(root.id()) => {
                positions.entry(root.id().to_string()).or_insert(position);
            }
            RequestedItemId::SystemRoot(_) => {}
        }
    }
    positions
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

#[cfg(test)]
mod boxset_projection_tests {
    use super::*;

    #[test]
    fn box_set_browse_projects_provider_ids_and_overview_when_requested() {
        let providers = normalize_collection_provider_ids(&json!({
            "tmdb": 10,
            "Imdb": "  ",
            "NullKey": null,
        }));
        assert_eq!(providers.get("Tmdb").map(String::as_str), Some("10"));
        assert!(!providers.contains_key("Imdb"));
        assert!(!providers.contains_key("NullKey"));

        let dto = BaseItemDto {
            id: Some("42".into()),
            name: Some("玩具总动员（系列）".into()),
            server_id: Some("srv".into()),
            overview: Some("皮克斯经典动画系列".into()),
            provider_ids: Some(providers),
            item_type: Some("BoxSet".into()),
            is_folder: Some(true),
            ..Default::default()
        };

        let projected = project_item_dto_with_image_options(
            dto,
            ItemProjection::Browse,
            Some("ProviderIds,Overview"),
            None,
            None,
            None,
        );
        assert_eq!(projected["ProviderIds"]["Tmdb"], "10");
        assert_eq!(projected["Overview"], "皮克斯经典动画系列");
    }
}
