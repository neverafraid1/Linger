//! MoviesService + TvShowsService + SuggestionsService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Digest;
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
    time::Duration,
};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_media_resource_id_cached;
use crate::routes::access::{
    apply_tag_visibility_policy, parental_rating_limit, parse_emby_query_user_id,
    require_item_access, require_item_row_access, visible_library_ids,
};
use crate::routes::items::{
    ItemListOptions, ItemProjection, finalize_item_list, find_person_record_for_user,
    next_up_episode_rows, next_up_global_episode_rows, project_items_with_image_options,
    rows_to_list_dtos_with_server_id,
};
use crate::state::ApiState;
use emby_db::{
    models::MediaItemRow,
    repo::{
        episode_catalog::{LocalEpisodeKey, RemoteEpisodeCatalogRow},
        items::ItemQuery,
    },
};
use emby_dto::{base_item::BaseItemDto, enums::LocationType};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Movies/Recommendations", get(get_movie_recommendations))
        .route("/Shows/NextUp", get(get_next_up))
        .route("/Shows/Missing", get(get_missing_episodes))
        .route("/Shows/Upcoming", get(get_upcoming))
        .route("/Shows/{id}/Seasons", get(get_seasons))
        .route("/Shows/{id}/Episodes", get(get_episodes))
        .route("/Shows/{id}/Similar", get(get_similar_items))
        .route("/Movies/{id}/Similar", get(get_similar_items))
        .route("/Trailers/{id}/Similar", get(get_similar_items))
        // Items 扩展
        .route("/Items/{id}/Ancestors", get(get_item_ancestors))
        .route("/Items/{id}/Similar", get(get_similar_items))
        .route("/Items/{id}/Tags/Add", post(add_item_tags))
        .route("/Items/{id}/Tags/Delete", post(delete_item_tags))
        .route("/Items/{id}/ThemeMedia", get(get_theme_media))
        .route("/Items/{id}/ThemeVideos", get(get_theme_videos))
        .route("/Items/{id}/ThemeSongs", get(get_theme_songs))
        .route("/Items/{id}/ThumbnailSet", get(get_thumbnail_set))
        .route(
            "/Videos/{id}/AdditionalParts",
            get(get_video_additional_parts),
        )
}

#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct BrowseQuery {
    #[serde(alias = "userId", alias = "userid", alias = "UserID")]
    user_id: Option<String>,
    #[serde(alias = "seriesId", alias = "seriesid", alias = "SeriesID")]
    series_id: Option<String>,
    #[serde(alias = "seasonId", alias = "seasonid", alias = "SeasonID")]
    season_id: Option<String>,
    #[serde(alias = "parentId", alias = "parentid", alias = "ParentID")]
    parent_id: Option<String>,
    #[serde(alias = "startIndex", alias = "startindex")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(alias = "limit")]
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    #[serde(alias = "categoryLimit", alias = "categorylimit")]
    category_limit: Option<String>,
    #[serde(alias = "itemLimit", alias = "itemlimit")]
    item_limit: Option<String>,
    #[serde(alias = "sortBy", alias = "sortby")]
    sort_by: Option<String>,
    #[serde(alias = "sortOrder", alias = "sortorder")]
    sort_order: Option<String>,
    #[serde(alias = "searchTerm", alias = "searchterm")]
    search_term: Option<String>,
    #[serde(alias = "filters")]
    filters: Option<String>,
    #[serde(alias = "isPlayed", alias = "isplayed")]
    is_played: Option<bool>,
    #[serde(alias = "isFavorite", alias = "isfavorite")]
    is_favorite: Option<bool>,
    #[serde(alias = "hasOverview", alias = "hasoverview")]
    has_overview: Option<bool>,
    #[serde(alias = "hasSubtitles", alias = "hassubtitles")]
    has_subtitles: Option<bool>,
    #[serde(alias = "inheritFromParent", alias = "inheritfromparent")]
    inherit_from_parent: Option<bool>,
    #[serde(alias = "isSpecialSeason", alias = "isspecialseason")]
    is_special_season: Option<bool>,
    #[serde(alias = "fields")]
    fields: Option<String>,
    #[serde(alias = "enableImages", alias = "enableimages")]
    enable_images: Option<bool>,
    #[serde(alias = "enableImageTypes", alias = "enableimagetypes")]
    enable_image_types: Option<String>,
    #[serde(alias = "imageTypeLimit", alias = "imagetypelimit")]
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    image_type_limit: Option<i32>,
    #[serde(alias = "enableUserData", alias = "enableuserdata")]
    enable_user_data: Option<bool>,
    #[serde(alias = "enableTotalRecordCount", alias = "enabletotalrecordcount")]
    enable_total_record_count: Option<bool>,
    #[serde(rename = "Ids", alias = "ids", alias = "IDs")]
    ids: Option<String>,
    #[serde(alias = "excludeItemIds", alias = "excludeitemids")]
    exclude_item_ids: Option<String>,
    #[serde(alias = "startItemId", alias = "startitemid")]
    start_item_id: Option<String>,
    #[serde(alias = "adjacentTo", alias = "adjacentto")]
    adjacent_to: Option<String>,
    #[serde(alias = "season")]
    season: Option<String>,
}

async fn get_movie_recommendations(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let category_limit = parse_recommendation_limit(q.category_limit.as_deref())?.unwrap_or(3);
    if category_limit <= 0 {
        return Ok(Json(json!([])));
    }
    // Emby accepts zero and negative ItemLimit values but falls back to its
    // internal per-category default rather than returning zero-item groups.
    let item_limit = parse_recommendation_limit(q.item_limit.as_deref())?
        .filter(|limit| *limit > 0)
        .unwrap_or(20) as i64;
    let mut access = crate::routes::access::UserAccessContext::load(&state, user_id).await?;
    let rating_limit = access.parental_rating_limit;

    if let Some(parent_id) = q.parent_id.as_deref() {
        validate_recommendation_parent_id(parent_id)?;
        if let Some(resolved_parent) =
            crate::middleware::public_ids::resolve_optional_parent_id(&state.inner, Some(parent_id))
                .await?
        {
            if access.visible_library_ids.contains(&resolved_parent) {
                access.visible_library_ids = vec![resolved_parent];
            } else {
                return Ok(Json(json!([])));
            }
        }
    }
    let visible_libraries = access.visible_library_ids.clone();

    let mut cache_library_ids = visible_libraries.clone();
    cache_library_ids.sort_unstable();
    let query_bytes = serde_json::to_vec(&json!({
        "Query": &q,
        "TagPolicy": access
            .tag_visibility_policy
            .as_ref()
            .map(|policy| (policy.inclusive, &policy.tags)),
    }))
    .map_err(|error| {
        AppError::InternalError(format!("Cannot encode recommendations cache key: {error}"))
    })?;
    let cache_key = format!(
        "movie-recommendations:{user_id}:rating={rating_limit:?}:query={}:libraries={}",
        hex::encode(sha2::Sha256::digest(query_bytes)),
        hex::encode(sha2::Sha256::digest(
            cache_library_ids
                .iter()
                .flat_map(|id| id.as_bytes().iter().copied())
                .collect::<Vec<u8>>(),
        )),
    );
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone());
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }

    let mut source_rows = recommendation_source_rows(&state, user_id, &access).await?;
    if source_rows.is_empty() {
        source_rows = recommendation_fallback_rows(&state, &access).await?;
    }

    const MAX_CANDIDATE_PEOPLE: usize = 60;
    let mut candidate_people: Vec<(RecommendationPerson, Uuid)> = Vec::new();
    let mut seen_people = std::collections::HashSet::new();
    'collect_people: for source in &source_rows {
        for person in recommendation_people(source) {
            let dedupe_key = person
                .id
                .as_deref()
                .map(|id| format!("id:{id}"))
                .unwrap_or_else(|| format!("name:{}", person.name.to_ascii_lowercase()));
            if !seen_people.insert(dedupe_key) {
                continue;
            }
            candidate_people.push((person, source.id));
            if candidate_people.len() >= MAX_CANDIDATE_PEOPLE {
                break 'collect_people;
            }
        }
    }

    let mut categories = Vec::new();
    if !candidate_people.is_empty() {
        let mut batch_ids = Vec::new();
        let mut batch_names = Vec::new();
        for (person, _) in &candidate_people {
            if let Some(id) = person.id.as_deref() {
                batch_ids.push(id.to_string());
            } else {
                batch_names.push(person.name.clone());
            }
        }
        let batch_limit = (i64::from(category_limit) * item_limit * 4).clamp(100, 600);
        let mut batch_query = ItemQuery {
            item_type: Some("Movie".into()),
            collapse_media_versions: true,
            person_ids: (!batch_ids.is_empty()).then_some(batch_ids),
            person_names: (!batch_names.is_empty()).then_some(batch_names),
            person_types: Some(vec!["Actor".into(), "Director".into()]),
            sort_by: Some("CommunityRating".into()),
            sort_order: Some("Descending".into()),
            limit: Some(batch_limit),
            skip_total_count: true,
            ..Default::default()
        };
        access.apply_to_item_query(&mut batch_query);
        let candidate_movies = emby_db::repo::items::query_items(&state.db, &batch_query)
            .await?
            .items;

        for (person, source_id) in candidate_people {
            let rows: Vec<MediaItemRow> = candidate_movies
                .iter()
                .filter(|row| {
                    row.id != source_id && row_matches_recommendation_person(row, &person)
                })
                .take(item_limit as usize)
                .cloned()
                .collect();
            let items = rows_to_list_dtos_with_server_id(
                rows,
                Some(state.config.server_id.as_str()),
                ItemProjection::Suggestions,
                None,
            );
            if items.is_empty() {
                continue;
            }
            let items = finalize_item_list(
                &state,
                items,
                user_id,
                ItemListOptions {
                    projection: ItemProjection::Suggestions,
                    fields: None,
                    enable_images: q.enable_images,
                    enable_image_types: q.enable_image_types.as_deref(),
                    image_type_limit: q.image_type_limit,
                    enable_user_data: q.enable_user_data,
                    include_tv_counts: false,
                },
            )
            .await?;
            let recommendation_type = if person.kind.eq_ignore_ascii_case("Director") {
                "HasDirectorFromRecentlyPlayed"
            } else {
                "HasActorFromRecentlyPlayed"
            };
            categories.push(json!({
                "RecommendationType": recommendation_type,
                "BaselineItemName": person.name,
                "CategoryId": recommendation_category_id(&person),
                "Items": items,
            }));
            if categories.len() >= category_limit as usize {
                let value = json!(categories);
                state
                    .cache_user_media_read_json(
                        user_id,
                        &cache_key,
                        &value,
                        Duration::from_secs(30),
                    )
                    .await;
                return Ok(Json(value));
            }
        }
    }
    let value = json!(categories);
    state
        .cache_user_media_read_json(user_id, &cache_key, &value, Duration::from_secs(30))
        .await;
    Ok(Json(value))
}

#[derive(Clone, Debug)]
struct RecommendationPerson {
    id: Option<String>,
    name: String,
    kind: String,
}

// Enough recent source titles to form several actor/director categories while
// keeping both the play-state lookup and the subsequent `ids = ANY(...)`
// media query bounded for users with long playback histories.
const RECOMMENDATION_RECENT_SOURCE_LIMIT: i64 = 50;

fn parse_recommendation_limit(value: Option<&str>) -> AppResult<Option<i32>> {
    value
        .map(|value| {
            value.parse::<i32>().map_err(|_| AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("The input string '{value}' was not in a correct format."),
            })
        })
        .transpose()
}

fn validate_recommendation_parent_id(value: &str) -> AppResult<()> {
    if Uuid::parse_str(value).is_ok() || value.parse::<i64>().is_ok() {
        return Ok(());
    }
    Err(AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })
}

async fn recommendation_source_rows(
    state: &ApiState,
    user_id: Uuid,
    access: &crate::routes::access::UserAccessContext,
) -> AppResult<Vec<emby_db::models::MediaItemRow>> {
    let ids = emby_db::repo::playstate::get_recently_played_item_ids_for_user(
        &state.db,
        user_id,
        Some("Movie"),
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        RECOMMENDATION_RECENT_SOURCE_LIMIT,
    )
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // The recently-played source itself must obey the same library, rating,
    // and tag visibility rules as the recommendation items.  Reading rows by
    // ID directly can otherwise expose a blocked title through its actor name.
    let mut query = ItemQuery {
        item_type: Some("Movie".into()),
        ids: Some(ids.clone()),
        collapse_media_versions: true,
        limit: Some(ids.len() as i64),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    let rows = emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items;
    let by_id: std::collections::HashMap<Uuid, emby_db::models::MediaItemRow> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    Ok(ids
        .into_iter()
        .filter_map(|id| by_id.get(&id).cloned())
        .collect())
}

async fn recommendation_fallback_rows(
    state: &ApiState,
    access: &crate::routes::access::UserAccessContext,
) -> AppResult<Vec<emby_db::models::MediaItemRow>> {
    let mut query = ItemQuery {
        item_type: Some("Movie".into()),
        collapse_media_versions: true,
        sort_by: Some("CommunityRating".into()),
        sort_order: Some("Descending".into()),
        limit: Some(50),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut query);
    Ok(emby_db::repo::items::query_items(&state.db, &query)
        .await?
        .items)
}

fn recommendation_people(row: &emby_db::models::MediaItemRow) -> Vec<RecommendationPerson> {
    row.people
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let name = value.get("Name")?.as_str()?.trim();
            let kind = value.get("Type").and_then(Value::as_str).unwrap_or("Actor");
            (kind.eq_ignore_ascii_case("Actor") || kind.eq_ignore_ascii_case("Director")).then(
                || RecommendationPerson {
                    id: value
                        .get("Id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    name: name.to_owned(),
                    kind: kind.to_owned(),
                },
            )
        })
        .collect()
}

fn row_matches_recommendation_person(
    row: &emby_db::models::MediaItemRow,
    person: &RecommendationPerson,
) -> bool {
    row.people.as_array().into_iter().flatten().any(|value| {
        let kind = value.get("Type").and_then(Value::as_str).unwrap_or("Actor");
        if !kind.eq_ignore_ascii_case(&person.kind) {
            return false;
        }
        if let Some(expected_id) = person.id.as_deref()
            && value
                .get("Id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == expected_id)
        {
            return true;
        }
        value
            .get("Name")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|name| name.eq_ignore_ascii_case(&person.name))
    })
}

fn recommendation_category_id(person: &RecommendationPerson) -> i64 {
    person
        .id
        .as_deref()
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .unwrap_or_else(|| stable_numeric_id(&person.name))
}

/// GET /Videos/{id}/AdditionalParts — 多段视频兼容入口。
async fn get_video_additional_parts(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_browse_resource_id(&state, &id, "Invalid item ID").await?;
    let item = require_item_access(&state, auth.user_id, uid).await?;
    let Some(item_path) = item.path.as_deref() else {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    };
    let Some(current_part) = multipart_info(item_path) else {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    };
    let Some(parent_dir) = std::path::Path::new(item_path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|p| !p.is_empty())
    else {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    };
    let sibling_paths = emby_db::repo::items::list_library_paths_under_prefix(
        &state.db,
        item.library_id,
        &parent_dir,
        1_000,
    )
    .await?;
    let matching_paths: Vec<String> = sibling_paths
        .into_iter()
        .filter(|sibling_path| {
            sibling_path != item_path
                && multipart_info(sibling_path).is_some_and(|info| {
                    info.dir_key == current_part.dir_key && info.base_key == current_part.base_key
                })
        })
        .collect();
    if matching_paths.is_empty() {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    }
    let matching_ids: Vec<Uuid> = emby_db::repo::items::get_scanner_items_by_paths(
        &state.db,
        item.library_id,
        &matching_paths,
    )
    .await?
    .into_iter()
    .map(|row| row.id)
    .filter(|id| *id != item.id)
    .collect();
    if matching_ids.is_empty() {
        return Ok(Json(json!({
            "Items": [],
            "TotalRecordCount": 0
        })));
    }

    let mut query = ItemQuery {
        library_id: Some(item.library_id),
        item_type: Some(item.r#type.clone()),
        ids: Some(matching_ids),
        parental_rating_limit: parental_rating_limit(&state, auth.user_id).await?,
        sort_by: Some("SortName".into()),
        sort_order: Some("Ascending".into()),
        limit: Some(100),
        ..Default::default()
    };
    apply_tag_visibility_policy(&state, auth.user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let mut part_rows = result
        .items
        .into_iter()
        .filter_map(|row| {
            if row.id == item.id {
                return None;
            }
            let info = row.path.as_deref().and_then(multipart_info)?;
            (info.dir_key == current_part.dir_key && info.base_key == current_part.base_key)
                .then_some((info.part_number, row))
        })
        .collect::<Vec<_>>();
    part_rows.sort_by_key(|(part_number, _)| *part_number);

    let items = rows_to_list_dtos_with_server_id(
        part_rows.into_iter().map(|(_, row)| row).collect(),
        Some(state.config.server_id.as_str()),
        ItemProjection::Browse,
        q.fields.as_deref(),
    );
    let items = project_items_with_image_options(
        items,
        ItemProjection::Browse,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    let total = items.len() as i32;
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MultipartInfo {
    dir_key: String,
    base_key: String,
    base_name: String,
    part_number: i32,
}

fn multipart_info(path: &str) -> Option<MultipartInfo> {
    static PART_RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = PART_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:^|[ ._\-\[\(])(?P<label>part|pt|cd|disc|disk|dvd)[ ._\-]*(?P<num>\d+)[\]\)]?$",
        )
        .expect("multipart filename regex must compile")
    });
    let path = std::path::Path::new(path);
    let stem = path.file_stem()?.to_str()?;
    let captures = re.captures(stem)?;
    let matched = captures.get(0)?;
    let part_number = captures.name("num")?.as_str().parse::<i32>().ok()?;
    let base_name = stem[..matched.start()]
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-' | '[' | '('))
        .to_string();
    if base_name.is_empty() {
        return None;
    }
    let dir_key = path
        .parent()
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    Some(MultipartInfo {
        dir_key,
        base_key: normalize_multipart_key(&base_name),
        base_name,
        part_number,
    })
}

fn normalize_multipart_key(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// GET /Items/{id}/ThumbnailSet — returns cached seek thumbnail metadata.
async fn get_thumbnail_set(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let width = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "Width",
    ) {
        Ok(width) => width,
        Err(error) => return error.into_response(),
    };
    let item = match crate::bif::accessible_bif_item(&state, auth.user_id, &id).await {
        Ok(Some(item)) => item,
        Ok(None) => return Json(json!({ "Thumbnails": [] })).into_response(),
        Err(error) => return error.into_response(),
    };
    let thumbnails: Vec<_> = crate::bif::cached_bif_asset(&state.inner, &item, width)
        .await
        .into_iter()
        .flat_map(|asset| asset.manifest.thumbnails)
        .map(|frame| {
            json!({
                "PositionTicks": frame.position_ticks,
                "ImageTag": frame.image_tag,
            })
        })
        .collect();
    Json(json!({ "Thumbnails": thumbnails })).into_response()
}

async fn get_next_up(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let limit = q.limit.unwrap_or(i64::MAX);
    let start = q.start_index.unwrap_or(0) as i64;
    let series_id = q
        .series_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(series_id) = series_id
        && !is_well_formed_show_resource_id(series_id)
    {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }

    let user_id = next_up_user_id(&state, &auth, q.user_id.as_deref()).await?;

    // A resolved Series narrows Next Up to that show's remaining episodes;
    // omitting SeriesId (or supplying another well-formed ID) returns the
    // global one-per-series Next Up feed.
    let selected_series_id = match series_id {
        Some(series_id) => match resolve_media_resource_id_cached(&state.inner, series_id).await? {
            Some(item_id) => match emby_db::repo::items::get_by_id(&state.db, item_id).await? {
                Some(item) if item.r#type == "Series" => Some(item_id),
                _ => None,
            },
            None => None,
        },
        None => None,
    };

    let access = crate::routes::access::UserAccessContext::load(&state, user_id).await?;
    let visible_library_ids = access.visible_library_ids;
    let effective_library_ids = if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        validate_recommendation_parent_id(parent_id)?;
        match resolve_media_resource_id_cached(&state.inner, parent_id).await? {
            Some(resolved) if visible_library_ids.contains(&resolved) => vec![resolved],
            Some(resolved)
                if emby_db::repo::libraries::get_by_id(&state.db, resolved)
                    .await?
                    .is_some() =>
            {
                Vec::new()
            }
            _ => visible_library_ids,
        }
    } else {
        visible_library_ids
    };
    let rating_limit = access.parental_rating_limit;
    let tag_policy = access.tag_visibility_policy;
    // Next Up performs a per-user watched-history aggregation twice (for the
    // page and its total). The result is invalidated with that user's media
    // cache whenever play state or visibility changes, so short shared Redis
    // caching removes repeated home-screen polls without serving stale state.
    let mut cache_library_ids = effective_library_ids.clone();
    cache_library_ids.sort_unstable();
    let cache_key_data = serde_json::to_vec(&json!({
        "Query": &q,
        "SelectedSeriesId": selected_series_id,
        "Libraries": cache_library_ids,
        "RatingLimit": rating_limit,
        "TagPolicy": tag_policy.as_ref().map(|policy| (policy.inclusive, &policy.tags)),
    }))
    .map_err(|error| {
        AppError::InternalError(format!("Cannot encode Next Up cache key: {error}"))
    })?;
    let cache_key = format!(
        "next-up:{user_id}:{}",
        hex::encode(sha2::Sha256::digest(cache_key_data))
    );
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }
    let cache_lock = state.media_read_cache_lock(cache_key.clone());
    let _cache_lock_guard = cache_lock.lock().await;
    if let Some(value) = state.cached_user_media_read_json(user_id, &cache_key).await {
        return Ok(Json(value));
    }
    let (next_up_rows, total) = match selected_series_id {
        Some(series_id) => {
            next_up_episode_rows(
                &state,
                user_id,
                &effective_library_ids,
                tag_policy.as_ref(),
                series_id,
                rating_limit,
                start,
                limit,
            )
            .await?
        }
        None => {
            next_up_global_episode_rows(
                &state,
                user_id,
                &effective_library_ids,
                tag_policy.as_ref(),
                rating_limit,
                start,
                limit,
            )
            .await?
        }
    };
    let items = rows_to_list_dtos_with_server_id(
        next_up_rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::Suggestions,
        q.fields.as_deref(),
    );
    let items = finalize_item_list(
        &state,
        items,
        user_id,
        ItemListOptions {
            projection: ItemProjection::Suggestions,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: false,
        },
    )
    .await?;
    let total = if q.enable_total_record_count == Some(false) {
        0
    } else {
        total
    };
    let value = json!({
        "Items": items,
        "TotalRecordCount": total
    });
    state
        .cache_user_media_read_json(user_id, &cache_key, &value, Duration::from_secs(30))
        .await;
    Ok(Json(value))
}

async fn next_up_user_id(
    state: &ApiState,
    auth: &AuthenticatedUser,
    requested: Option<&str>,
) -> AppResult<Uuid> {
    // An authenticated user's token is authoritative when UserId is omitted.
    // Yamby uses this form even for administrators; requiring the redundant
    // query value turns a valid home/show request into a 500.
    let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(auth.user_id);
    };
    if !auth.is_admin {
        return Ok(auth.user_id);
    }
    let user_id = Uuid::parse_str(requested).map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    })?;
    if emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .is_none()
    {
        return Err(next_up_object_reference_error());
    }
    Ok(user_id)
}

fn next_up_object_reference_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

async fn get_missing_episodes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<Json<Value>> {
    virtual_episode_response(&state, &auth, &q, VirtualEpisodeKind::Missing).await
}

async fn get_upcoming(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<Json<Value>> {
    virtual_episode_response(&state, &auth, &q, VirtualEpisodeKind::Upcoming).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualEpisodeKind {
    Missing,
    Upcoming,
}

async fn virtual_episode_response(
    state: &ApiState,
    auth: &AuthenticatedUser,
    q: &BrowseQuery,
    kind: VirtualEpisodeKind,
) -> AppResult<Json<Value>> {
    let user_id = user_id_from_query(auth, q.user_id.as_deref())?;
    let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
    let mut series_query = ItemQuery {
        item_type: Some("Series".into()),
        sort_by: Some("SortName".into()),
        sort_order: Some("Ascending".into()),
        skip_total_count: true,
        ..Default::default()
    };
    access.apply_to_item_query(&mut series_query);
    if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !is_well_formed_show_resource_id(parent_id) {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            });
        }
        let series_row = require_show_series(state, parent_id).await?;
        require_item_row_access(state, user_id, &series_row).await?;
        series_query.ids = Some(vec![series_row.id]);
    }
    let series = emby_db::repo::items::query_items(&state.db, &series_query)
        .await?
        .items;
    let series_ids = series.iter().map(|row| row.id).collect::<Vec<_>>();
    let series_by_id = series
        .into_iter()
        .map(|row| (row.id, row))
        .collect::<HashMap<_, _>>();
    let local_episode_keys =
        emby_db::repo::episode_catalog::local_episode_keys(&state.db, &series_ids)
            .await?
            .into_iter()
            .collect::<HashSet<_>>();
    let now = chrono::Utc::now();
    let mut entries = emby_db::repo::episode_catalog::get_for_series_ids(&state.db, &series_ids)
        .await?
        .into_iter()
        .filter(|entry| {
            !local_episode_keys.contains(&LocalEpisodeKey {
                series_id: entry.series_id,
                season_number: entry.season_number,
                episode_number: entry.episode_number,
            })
        })
        .filter(|entry| match (kind, entry.premiere_date) {
            (VirtualEpisodeKind::Missing, Some(premiere_date)) => premiere_date <= now,
            (VirtualEpisodeKind::Upcoming, Some(premiere_date)) => premiere_date > now,
            (_, None) => false,
        })
        .collect::<Vec<_>>();
    // TvShowsService keeps these remote entries in aired order. Generic
    // browse sort/filter switches do not alter Missing or Upcoming results.
    entries.sort_by_key(|entry| {
        (
            entry.premiere_date,
            entry.series_id,
            entry.season_number,
            entry.episode_number,
        )
    });
    let total = entries.len();
    let start = q.start_index.unwrap_or(0).max(0) as usize;
    let take = q.limit.unwrap_or(i64::MAX).max(0) as usize;
    let items = entries
        .into_iter()
        .skip(start)
        .take(take)
        .filter_map(|entry| {
            series_by_id
                .get(&entry.series_id)
                .map(|series| virtual_episode_dto(state, series, entry))
        })
        .collect::<Vec<_>>();

    Ok(Json(json!({
        "Items": project_virtual_episode_items(items),
        "TotalRecordCount": total
    })))
}

fn virtual_episode_dto(
    state: &ApiState,
    series: &MediaItemRow,
    entry: RemoteEpisodeCatalogRow,
) -> BaseItemDto {
    let image_tags: HashMap<String, String> =
        serde_json::from_value(series.image_tags.clone()).unwrap_or_default();
    let series_primary_image_tag = image_tags.get("Primary").cloned();
    let series_thumb_image_tag = image_tags.get("Thumb").cloned();
    BaseItemDto {
        name: entry.name,
        server_id: Some(state.config.server_id.clone()),
        overview: entry.overview,
        premiere_date: entry.premiere_date.map(crate::routes::library::emby_date),
        production_year: entry.production_year,
        index_number: Some(entry.episode_number),
        parent_index_number: Some(entry.season_number),
        provider_ids: Some(HashMap::new()),
        item_type: Some("Episode".into()),
        series_name: Some(series.name.clone()),
        series_id: Some(series.public_id.to_string()),
        series_primary_image_tag,
        parent_thumb_item_id: series_thumb_image_tag
            .as_ref()
            .map(|_| series.public_id.to_string()),
        parent_thumb_image_tag: series_thumb_image_tag,
        location_type: Some(LocationType::Virtual),
        ..Default::default()
    }
}

/// Missing and upcoming episodes deliberately have no local item ID. Emby
/// projects them into this compact virtual shape rather than a normal episode
/// DTO with file, image, and playback fields.
fn project_virtual_episode_items(items: Vec<BaseItemDto>) -> Vec<Value> {
    const KEYS: [&str; 15] = [
        "Name",
        "ServerId",
        "PremiereDate",
        "Overview",
        "ProductionYear",
        "IndexNumber",
        "ParentIndexNumber",
        "ProviderIds",
        "Type",
        "SeriesName",
        "SeriesId",
        "SeriesPrimaryImageTag",
        "ParentThumbItemId",
        "ParentThumbImageTag",
        "LocationType",
    ];

    items
        .into_iter()
        .map(|item| {
            let mut object = match serde_json::to_value(item) {
                Ok(Value::Object(object)) => object,
                _ => Map::new(),
            };
            object.retain(|key, _| KEYS.contains(&key.as_str()));
            object.entry("ProviderIds").or_insert_with(|| json!({}));
            Value::Object(object)
        })
        .collect()
}

async fn get_seasons(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let series_row = require_show_series(&state, &id).await?;
    let series_id = series_row.id;
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    require_item_row_access(&state, user_id, &series_row).await?;
    let id_filter = show_id_filter(&state, &q).await?;
    let (sort_by, sort_order) = show_sort_options(&q);
    let (enable_chinese_search, enable_pinyin_sort) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.enable_chinese_search,
            rt.enhancements.enable_pinyin_sort,
        )
    };
    let mut query = ItemQuery {
        series_id: Some(series_id),
        library_ids: Some(visible_library_ids(&state, user_id).await?),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        item_type: Some("Season".into()),
        sort_by: Some(sort_by),
        sort_order: Some(sort_order),
        enable_chinese_search,
        enable_pinyin_sort,
        ids: id_filter.ids.clone(),
        exclude_ids: id_filter.exclude_ids.clone(),
        start_index: show_id_filter_start_index(&q, &id_filter),
        limit: show_id_filter_limit(&q, &id_filter),
        skip_total_count: q.enable_total_record_count == Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    apply_show_item_filters(&q, &mut query, user_id);
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let rows = apply_show_id_filter_pagination(result.items, &q, &id_filter);
    let items = rows_to_list_dtos_with_server_id(
        rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::ShowBrowse,
        q.fields.as_deref(),
    );
    let items = finalize_item_list(
        &state,
        items,
        user_id,
        ItemListOptions {
            projection: ItemProjection::ShowBrowse,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: true,
        },
    )
    .await?;
    let total = browse_total_record_count(&q, result.total_count as i32);
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

async fn get_episodes(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let show_target = require_show_episodes_target(&state, &id).await?;
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    if let Some(ref item) = show_target.access_item_row {
        require_item_row_access(&state, user_id, item).await?;
    } else {
        require_item_access(&state, user_id, show_target.access_item_id).await?;
    }
    let id_filter = show_id_filter(&state, &q).await?;
    let start_item_id = match q
        .start_item_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => resolve_media_resource_id_cached(&state.inner, raw).await?,
        None => None,
    };
    let adjacent_to_id = if start_item_id.is_none() {
        match q
            .adjacent_to
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(raw) => resolve_media_resource_id_cached(&state.inner, raw).await?,
            None => None,
        }
    } else {
        None
    };
    let manual_episode_window = start_item_id.is_some() || adjacent_to_id.is_some();
    let start_item_entity_id = match start_item_id {
        Some(target) => emby_db::repo::items::entity_id_for_version(&state.db, target).await?,
        None => None,
    };
    let adjacent_to_entity_id = match adjacent_to_id {
        Some(target) => emby_db::repo::items::entity_id_for_version(&state.db, target).await?,
        None => None,
    };
    let (sort_by, sort_order) = show_sort_options(&q);
    let (enable_chinese_search, enable_pinyin_sort) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.enable_chinese_search,
            rt.enhancements.enable_pinyin_sort,
        )
    };
    let mut query = ItemQuery {
        item_type: Some("Episode".into()),
        library_ids: Some(visible_library_ids(&state, user_id).await?),
        parental_rating_limit: parental_rating_limit(&state, user_id).await?,
        sort_by: Some(sort_by),
        sort_order: Some(sort_order),
        enable_chinese_search,
        enable_pinyin_sort,
        ids: id_filter.ids.clone(),
        exclude_ids: id_filter.exclude_ids.clone(),
        start_index: if manual_episode_window {
            0
        } else {
            show_id_filter_start_index(&q, &id_filter)
        },
        limit: if manual_episode_window {
            None
        } else {
            show_id_filter_limit(&q, &id_filter)
        },
        skip_total_count: q.enable_total_record_count == Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    apply_show_item_filters(&q, &mut query, user_id);
    apply_tag_visibility_policy(&state, user_id, &mut query).await?;
    if let Some(parent_id) = q
        .parent_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        // The generic BaseItemsRequest parser validates ParentId here, but
        // TvShowsService does not use it to replace the series path scope.
        validate_recommendation_parent_id(parent_id)?;
    }
    let requested_season_id = if let Some(season_id) = q
        .season_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        // A supplied SeasonId takes precedence over the series path and may
        // intentionally point to a season from another show.
        Some(require_show_season_id(&state, season_id).await?)
    } else {
        None
    };
    let requested_season_number =
        if requested_season_id.is_none() && show_target.season_id.is_none() {
            parse_show_season_number(q.season.as_deref())?
        } else {
            None
        };
    let (series_id, season_id, parent_index_number) =
        episode_query_scope(&show_target, requested_season_id, requested_season_number);
    query.series_id = series_id;
    query.season_id = season_id;
    query.parent_index_number = parent_index_number;
    let result = emby_db::repo::items::query_items(&state.db, &query).await?;
    let mut total_count = result.total_count as i32;
    let rows = if manual_episode_window {
        let mut all_rows = result.items;
        if id_filter.requires_manual_pagination() {
            all_rows.sort_by_key(|row| {
                id_filter
                    .requested_order
                    .iter()
                    .position(|id| *id == row.id)
                    .unwrap_or(usize::MAX)
            });
        }
        let take = q.limit.unwrap_or(i64::MAX).max(0) as usize;
        if let Some(target) = start_item_id {
            if let Some(pos) = all_rows.iter().position(|row| {
                row.id == target || start_item_entity_id.is_some_and(|eid| row.entity_id == eid)
            }) {
                let remaining = all_rows.split_off(pos);
                total_count = remaining.len() as i32;
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                remaining.into_iter().skip(start).take(take).collect()
            } else {
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                all_rows.into_iter().skip(start).take(take).collect()
            }
        } else if let Some(target) = adjacent_to_id {
            total_count = all_rows.len() as i32;
            if let Some(pos) = all_rows.iter().position(|row| {
                row.id == target || adjacent_to_entity_id.is_some_and(|eid| row.entity_id == eid)
            }) {
                let window_start = pos.saturating_sub(1);
                all_rows.into_iter().skip(window_start).take(take).collect()
            } else {
                let start = q.start_index.unwrap_or(0).max(0) as usize;
                all_rows.into_iter().skip(start).take(take).collect()
            }
        } else {
            all_rows
        }
    } else {
        apply_show_id_filter_pagination(result.items, &q, &id_filter)
    };
    let items = rows_to_list_dtos_with_server_id(
        rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::ShowBrowse,
        q.fields.as_deref(),
    );
    let items = finalize_item_list(
        &state,
        items,
        user_id,
        ItemListOptions {
            projection: ItemProjection::ShowBrowse,
            fields: q.fields.as_deref(),
            enable_images: q.enable_images,
            enable_image_types: q.enable_image_types.as_deref(),
            image_type_limit: q.image_type_limit,
            enable_user_data: q.enable_user_data,
            include_tv_counts: false,
        },
    )
    .await?;
    let total = browse_total_record_count(&q, total_count);
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

struct ShowEpisodesTarget {
    series_id: Uuid,
    season_id: Option<Uuid>,
    access_item_id: Uuid,
    access_item_row: Option<MediaItemRow>,
}

async fn require_show_episodes_target(state: &ApiState, id: &str) -> AppResult<ShowEpisodesTarget> {
    let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? else {
        return Err(requested_show_item_not_found());
    };
    let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? else {
        return Err(requested_show_item_not_found());
    };
    match item.r#type.as_str() {
        "Series" => Ok(ShowEpisodesTarget {
            series_id: item.id,
            season_id: None,
            access_item_id: item.id,
            access_item_row: Some(item),
        }),
        "Season" => {
            let Some(series_id) = item.series_id else {
                return Err(requested_show_item_not_found());
            };
            Ok(ShowEpisodesTarget {
                series_id,
                season_id: Some(item.id),
                access_item_id: series_id,
                access_item_row: None,
            })
        }
        _ => Err(requested_show_item_not_found()),
    }
}

fn episode_query_scope(
    target: &ShowEpisodesTarget,
    requested_season_id: Option<Uuid>,
    requested_season_number: Option<i32>,
) -> (Option<Uuid>, Option<Uuid>, Option<i32>) {
    if let Some(season_id) = requested_season_id {
        (None, Some(season_id), None)
    } else if let Some(season_id) = target.season_id {
        (None, Some(season_id), None)
    } else {
        (Some(target.series_id), None, requested_season_number)
    }
}

async fn require_show_series(state: &ApiState, id: &str) -> AppResult<MediaItemRow> {
    let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? else {
        return Err(requested_show_item_not_found());
    };
    match emby_db::repo::items::get_by_id(&state.db, item_id).await? {
        Some(item) if item.r#type == "Series" => Ok(item),
        Some(_) | None => Err(requested_show_item_not_found()),
    }
}

async fn require_show_season_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    if !is_well_formed_show_resource_id(id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? else {
        return Err(requested_show_item_not_found());
    };
    match emby_db::repo::items::get_by_id(&state.db, item_id).await? {
        Some(item) if item.r#type == "Season" => Ok(item_id),
        Some(_) | None => Err(requested_show_item_not_found()),
    }
}

fn is_well_formed_show_resource_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok() || id.parse::<i64>().is_ok()
}

fn requested_show_item_not_found() -> AppError {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: "找不到所请求的项目。可能已从服务器中删除了。".into(),
    }
}

fn parse_show_season_number(value: Option<&str>) -> AppResult<Option<i32>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    value.parse::<i32>().map(Some).map_err(|error| {
        let message = match error.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                "Value was either too large or too small for an Int32.".into()
            }
            _ => format!("The input string '{value}' was not in a correct format."),
        };
        AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
        }
    })
}

fn browse_total_record_count(query: &BrowseQuery, total: i32) -> i32 {
    if query.enable_total_record_count == Some(false) {
        0
    } else {
        total
    }
}

fn browse_has_filter(filters: Option<&str>, needle: &str) -> bool {
    filters
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .any(|filter| filter.eq_ignore_ascii_case(needle))
}

fn browse_requested_is_played(query: &BrowseQuery) -> Option<bool> {
    query.is_played.or_else(|| {
        if browse_has_filter(query.filters.as_deref(), "IsPlayed") {
            Some(true)
        } else if browse_has_filter(query.filters.as_deref(), "IsUnplayed") {
            Some(false)
        } else {
            None
        }
    })
}

fn browse_requested_is_favorite(query: &BrowseQuery) -> Option<bool> {
    query
        .is_favorite
        .or_else(|| browse_has_filter(query.filters.as_deref(), "IsFavorite").then_some(true))
}

fn apply_show_item_filters(query: &BrowseQuery, item_query: &mut ItemQuery, user_id: Uuid) {
    let is_played = browse_requested_is_played(query);
    let is_favorite = browse_requested_is_favorite(query);
    item_query.name_contains = query.search_term.clone();
    item_query.is_played = is_played;
    item_query.is_favorite = is_favorite;
    item_query.has_overview = query.has_overview;
    item_query.has_subtitles = query.has_subtitles;
    item_query.is_special_season = query.is_special_season;
    if is_played.is_some() || is_favorite.is_some() {
        item_query.user_id = Some(user_id);
    }
}

fn show_sort_options(query: &BrowseQuery) -> (String, String) {
    let fields: Vec<String> = query
        .sort_by
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(|field| field.to_ascii_lowercase())
        .collect();
    let sort_by = if fields.iter().any(|field| field == "parentindexnumber") {
        Some("ParentIndexNumber")
    } else if fields.iter().any(|field| field == "indexnumber") {
        Some("IndexNumber")
    } else if fields.iter().any(|field| field == "datecreated") {
        Some("DateCreated")
    } else if fields.iter().any(|field| field == "premieredate") {
        Some("PremiereDate")
    } else if fields.iter().any(|field| field == "productionyear") {
        Some("ProductionYear")
    } else if fields.iter().any(|field| field == "communityrating") {
        Some("CommunityRating")
    } else if fields.iter().any(|field| field == "runtime") {
        Some("Runtime")
    } else {
        None
    };
    match sort_by {
        Some(sort_by) => (
            sort_by.into(),
            query
                .sort_order
                .clone()
                .filter(|order| !order.trim().is_empty())
                .unwrap_or_else(|| "Ascending".into()),
        ),
        // TvShowsService keeps its natural episode order for unsupported sort
        // names (for example SortName); merely sending SortOrder does not
        // reverse that default order.  Across a Series, that natural order
        // must include the season number before the episode number: clients
        // use this full response as their playback queue.
        None => ("ParentIndexNumber".into(), "Ascending".into()),
    }
}

#[derive(Default)]
struct ShowIdFilter {
    ids: Option<Vec<Uuid>>,
    exclude_ids: Option<Vec<Uuid>>,
    requested_order: Vec<Uuid>,
}

impl ShowIdFilter {
    fn requires_manual_pagination(&self) -> bool {
        !self.requested_order.is_empty()
    }
}

async fn show_id_filter(state: &ApiState, query: &BrowseQuery) -> AppResult<ShowIdFilter> {
    let requested_order = parse_show_item_ids(state, query.ids.as_deref()).await?;
    let excluded = parse_show_item_ids(state, query.exclude_item_ids.as_deref()).await?;
    let ids_supplied = has_nonempty_csv_value(query.ids.as_deref());
    let excluded_supplied = has_nonempty_csv_value(query.exclude_item_ids.as_deref());
    Ok(ShowIdFilter {
        // An explicit but unknown numeric Id must match nothing rather than
        // silently falling back to the unfiltered show scope.
        ids: ids_supplied.then(|| {
            if requested_order.is_empty() {
                vec![Uuid::nil()]
            } else {
                requested_order.clone()
            }
        }),
        exclude_ids: excluded_supplied.then_some(excluded),
        requested_order,
    })
}

async fn parse_show_item_ids(state: &ApiState, value: Option<&str>) -> AppResult<Vec<Uuid>> {
    let mut ids = Vec::new();
    for value in value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if !is_well_formed_show_resource_id(value) {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            });
        }
        if let Some(id) = resolve_media_resource_id_cached(&state.inner, value).await? {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

fn has_nonempty_csv_value(value: Option<&str>) -> bool {
    value
        .unwrap_or_default()
        .split(',')
        .any(|value| !value.trim().is_empty())
}

fn show_id_filter_start_index(query: &BrowseQuery, filter: &ShowIdFilter) -> i64 {
    filter
        .requires_manual_pagination()
        .then_some(0)
        .unwrap_or_else(|| query.start_index.unwrap_or(0))
}

fn show_id_filter_limit(query: &BrowseQuery, filter: &ShowIdFilter) -> Option<i64> {
    filter
        .requires_manual_pagination()
        .then_some(None)
        .unwrap_or(query.limit)
}

fn apply_show_id_filter_pagination(
    mut rows: Vec<emby_db::models::MediaItemRow>,
    query: &BrowseQuery,
    filter: &ShowIdFilter,
) -> Vec<emby_db::models::MediaItemRow> {
    if !filter.requires_manual_pagination() {
        return rows;
    }
    rows.sort_by_key(|row| {
        filter
            .requested_order
            .iter()
            .position(|id| *id == row.id)
            .unwrap_or(usize::MAX)
    });
    let start = query.start_index.unwrap_or(0).max(0) as usize;
    let take = query.limit.unwrap_or(i64::MAX).max(0) as usize;
    rows.into_iter().skip(start).take(take).collect()
}

fn user_id_from_query(auth: &AuthenticatedUser, requested: Option<&str>) -> AppResult<Uuid> {
    let user_id = parse_emby_query_user_id(requested)?.unwrap_or(auth.user_id);
    if !auth.is_admin && auth.user_id != user_id {
        return Err(emby_core::error::AppError::Forbidden(
            "Cannot access another user's items".into(),
        ));
    }
    Ok(user_id)
}

async fn parse_browse_resource_id(state: &ApiState, id: &str, message: &str) -> AppResult<Uuid> {
    resolve_media_resource_id_cached(&state.inner, id)
        .await?
        .ok_or_else(|| AppError::ValidationError(message.into()))
}

/// GET /Items/{id}/Ancestors — 返回面包屑导航路径
async fn get_item_ancestors(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_browse_resource_id(&state, &id, "Invalid item ID").await?;
    require_item_access(&state, auth.user_id, uid).await?;
    let rows = emby_db::repo::items::get_ancestors(&state.db, uid).await?;

    let items = rows_to_list_dtos_with_server_id(
        rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::Ancestor,
        q.fields.as_deref(),
    );
    let items = project_items_with_image_options(
        items,
        ItemProjection::Ancestor,
        q.fields.as_deref(),
        q.enable_images,
        q.enable_image_types.as_deref(),
        q.image_type_limit,
    );
    Ok(Json(items))
}

/// GET /Items/{id}/Similar — 相似内容推荐
async fn get_similar_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let uid = match resolve_media_resource_id_cached(&state.inner, &id).await? {
        Some(uid) => uid,
        None if id.contains("person-") => {
            return Ok(Json(json!({
                "Items": [],
                "TotalRecordCount": 0,
            })));
        }
        // Emby exposes people with stable numeric IDs. Its generic Similar
        // endpoint accepts those IDs and returns an empty result set rather
        // than treating them as malformed media-item UUIDs.
        None if find_person_record_for_user(&state, auth.user_id, &id)
            .await?
            .is_some() =>
        {
            return Ok(Json(json!({
                "Items": [],
                "TotalRecordCount": 0,
            })));
        }
        None => {
            return Err(emby_core::error::AppError::ValidationError(
                "Invalid item ID".into(),
            ));
        }
    };

    // 获取当前 item 的类型和 genres
    let item = require_item_access(&state, user_id, uid).await?;
    let access = crate::routes::access::UserAccessContext::load(&state, user_id).await?;

    let limit = q.limit.unwrap_or(i64::MAX).max(0);

    let rows = emby_db::repo::items::get_similar_items(
        &state.db,
        uid,
        &item.r#type,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access
            .tag_visibility_policy
            .as_ref()
            .map(|p| p.tags.as_slice()),
        access
            .tag_visibility_policy
            .as_ref()
            .is_some_and(|p| p.inclusive),
        limit,
    )
    .await?;

    let items = rows_to_list_dtos_with_server_id(
        rows,
        Some(state.config.server_id.as_str()),
        ItemProjection::Browse,
        q.fields.as_deref(),
    );
    let items = finalize_item_list(
        &state,
        items,
        user_id,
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
    let total = items.len() as i32;
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total
    })))
}

fn extract_tag_names(body: &serde_json::Value) -> Option<Vec<String>> {
    let tags = body
        .get("Tags")
        .or_else(|| body.get("tags"))
        .and_then(Value::as_array)?;
    let names = tags
        .iter()
        .filter_map(|v| {
            v.as_str().or_else(|| {
                v.get("Name")
                    .or_else(|| v.get("name"))
                    .and_then(Value::as_str)
            })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    Some(names)
}

/// POST /Items/{id}/Tags/Add
async fn add_item_tags(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(emby_core::error::AppError::Forbidden(
            "Admin access required".into(),
        ));
    }
    let uid = parse_browse_resource_id(&state, &id, "Invalid item ID").await?;

    if let Some(new_tags) = extract_tag_names(&body) {
        // Merge with existing tags
        emby_db::repo::items::add_entity_tags_for_version(&state.db, uid, &new_tags).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST /Items/{id}/Tags/Delete
async fn delete_item_tags(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(emby_core::error::AppError::Forbidden(
            "Admin access required".into(),
        ));
    }
    let uid = parse_browse_resource_id(&state, &id, "Invalid item ID").await?;

    if let Some(del_tags) = extract_tag_names(&body) {
        emby_db::repo::items::remove_entity_tags_for_version(&state.db, uid, &del_tags).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// GET /Items/{id}/ThemeMedia — 主题媒体。
async fn get_theme_media(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let _user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let owner_id = theme_owner_id(&state, &id, q.inherit_from_parent.unwrap_or(false)).await?;
    Ok(Json(empty_theme_media_result(owner_id)))
}

/// GET /Items/{id}/ThemeVideos — 主题视频。
async fn get_theme_videos(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let _user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let owner_id = theme_owner_id(&state, &id, q.inherit_from_parent.unwrap_or(false)).await?;
    Ok(Json(json!({
        "Items": [],
        "TotalRecordCount": 0,
        "OwnerId": owner_id,
    })))
}

/// GET /Items/{id}/ThemeSongs — 主题音乐（video-only: empty result）
async fn get_theme_songs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> AppResult<impl IntoResponse> {
    let _user_id = user_id_from_query(&auth, q.user_id.as_deref())?;
    let owner_id = theme_owner_id(&state, &id, q.inherit_from_parent.unwrap_or(false)).await?;
    Ok(Json(json!({
        "Items": [],
        "TotalRecordCount": 0,
        "OwnerId": owner_id,
    })))
}

fn empty_theme_media_result(owner_id: i64) -> Value {
    json!({
        "ThemeVideosResult": {
            "OwnerId": owner_id,
            "Items": [],
            "TotalRecordCount": 0,
        },
        "ThemeSongsResult": {
            "OwnerId": owner_id,
            "Items": [],
            "TotalRecordCount": 0,
        },
        "SoundtrackSongsResult": {
            "OwnerId": 0,
            "Items": [],
            "TotalRecordCount": 0,
        },
    })
}

async fn theme_owner_id(state: &ApiState, id: &str, inherit_from_parent: bool) -> AppResult<i64> {
    if !crate::middleware::public_ids::is_well_formed_media_resource_id(id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    if inherit_from_parent {
        // The current reference falls back to its root theme owner when no
        // inherited theme media exists, rather than returning the immediate
        // Season or Series parent ID.
        return Ok(1);
    }
    if let Some(item_id) = resolve_media_resource_id_cached(&state.inner, id).await? {
        if let Some(item) = emby_db::repo::items::get_by_id(&state.db, item_id).await? {
            return Ok(item.public_id);
        }
    }
    // Emby uses its default theme owner for unknown numeric and legacy UUID
    // values rather than reporting the missing resource.
    Ok(1)
}

fn stable_numeric_id(value: &str) -> i64 {
    let digits: String = value.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if let Ok(parsed) = digits.parse::<i64>() {
        return parsed.max(1);
    }
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash % 2_147_483_647) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_info_detects_cd_suffix() {
        let info = multipart_info("/media/Movie Name CD2.mkv").unwrap();
        assert_eq!(info.base_name, "Movie Name");
        assert_eq!(info.base_key, "moviename");
        assert_eq!(info.part_number, 2);
    }

    #[test]
    fn multipart_info_detects_part_suffix() {
        let first = multipart_info("/media/Movie.Name.Part 01.mp4").unwrap();
        let second = multipart_info("/media/Movie Name - part2.mp4").unwrap();
        assert_eq!(first.base_key, second.base_key);
        assert_eq!(first.part_number, 1);
        assert_eq!(second.part_number, 2);
    }

    #[test]
    fn empty_theme_media_result_matches_emby_empty_shape() {
        assert_eq!(
            empty_theme_media_result(42),
            json!({
                "ThemeVideosResult": { "OwnerId": 42, "Items": [], "TotalRecordCount": 0 },
                "ThemeSongsResult": { "OwnerId": 42, "Items": [], "TotalRecordCount": 0 },
                "SoundtrackSongsResult": { "OwnerId": 0, "Items": [], "TotalRecordCount": 0 },
            })
        );
    }

    #[test]
    fn invalid_browse_user_id_matches_emby_plain_text_error() {
        let auth = AuthenticatedUser {
            user_id: Uuid::nil(),
            is_admin: true,
            is_api_key: true,
            device_id: String::new(),
            client_name: None,
            token: String::new(),
            session_id: String::new(),
        };
        match user_id_from_query(&auth, Some("not-an-id")).unwrap_err() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Unrecognized Guid format.");
            }
            error => panic!("expected plain-text Emby error, got {error:?}"),
        }
    }

    #[test]
    fn stable_numeric_id_uses_nonzero_fallback_for_zero_guid() {
        assert_eq!(stable_numeric_id("00000000-0000-0000-0000-000000000000"), 1);
    }

    #[test]
    fn recommendation_limits_preserve_emby_parse_failures() {
        assert_eq!(parse_recommendation_limit(None).unwrap(), None);
        assert_eq!(parse_recommendation_limit(Some("0")).unwrap(), Some(0));
        assert_eq!(parse_recommendation_limit(Some("-1")).unwrap(), Some(-1));
        let error = parse_recommendation_limit(Some("not-a-number")).unwrap_err();
        assert!(matches!(
            error,
            AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                ..
            }
        ));
        assert_eq!(
            error.to_string(),
            "The input string 'not-a-number' was not in a correct format."
        );
    }

    #[test]
    fn recommendation_parent_validation_accepts_emby_resource_id_forms() {
        assert!(validate_recommendation_parent_id("42").is_ok());
        assert!(validate_recommendation_parent_id("00000000-0000-0000-0000-000000000000").is_ok());
        let error = validate_recommendation_parent_id("not-an-item").unwrap_err();
        assert_eq!(error.to_string(), "Unrecognized Guid format.");
    }

    #[test]
    fn recommendation_category_id_prefers_numeric_person_id() {
        let numeric = RecommendationPerson {
            id: Some("1234".into()),
            name: "Example Actor".into(),
            kind: "Actor".into(),
        };
        let opaque = RecommendationPerson {
            id: Some("tmdb:1234".into()),
            name: "Example Actor".into(),
            kind: "Actor".into(),
        };
        assert_eq!(recommendation_category_id(&numeric), 1234);
        assert_eq!(
            recommendation_category_id(&opaque),
            stable_numeric_id("Example Actor")
        );
    }

    #[test]
    fn show_resource_errors_preserve_emby_literals() {
        assert!(is_well_formed_show_resource_id("42"));
        assert!(is_well_formed_show_resource_id(
            "00000000-0000-0000-0000-000000000000"
        ));
        assert!(!is_well_formed_show_resource_id("not-an-item"));

        match requested_show_item_not_found() {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(message, "找不到所请求的项目。可能已从服务器中删除了。");
            }
            other => panic!("expected plain-text Emby error, got {other:?}"),
        }
    }

    #[test]
    fn episode_query_scope_accepts_yamby_season_path() {
        let series = Uuid::new_v4();
        let season = Uuid::new_v4();
        let season_target = ShowEpisodesTarget {
            series_id: series,
            season_id: Some(season),
            access_item_id: series,
            access_item_row: None,
        };
        assert_eq!(
            episode_query_scope(&season_target, Some(season), None),
            (None, Some(season), None)
        );
        assert_eq!(
            episode_query_scope(&season_target, None, None),
            (None, Some(season), None)
        );

        let series_target = ShowEpisodesTarget {
            series_id: series,
            season_id: None,
            access_item_id: series,
            access_item_row: None,
        };
        assert_eq!(
            episode_query_scope(&series_target, None, Some(4)),
            (Some(series), None, Some(4))
        );
    }

    #[test]
    fn show_season_parser_matches_emby_empty_and_format_behavior() {
        assert_eq!(parse_show_season_number(None).unwrap(), None);
        assert_eq!(parse_show_season_number(Some("   ")).unwrap(), None);
        assert_eq!(parse_show_season_number(Some(" 2 ")).unwrap(), Some(2));

        let malformed = parse_show_season_number(Some("wat")).unwrap_err();
        assert_eq!(
            malformed.to_string(),
            "The input string 'wat' was not in a correct format."
        );
        let overflow = parse_show_season_number(Some("2147483648")).unwrap_err();
        assert_eq!(
            overflow.to_string(),
            "Value was either too large or too small for an Int32."
        );
    }

    #[test]
    fn show_browse_total_can_be_suppressed_without_hiding_items() {
        assert_eq!(browse_total_record_count(&BrowseQuery::default(), 7), 7);
        assert_eq!(
            browse_total_record_count(
                &BrowseQuery {
                    enable_total_record_count: Some(false),
                    ..Default::default()
                },
                7,
            ),
            0
        );
    }

    #[test]
    fn show_browse_filters_follow_emby_item_filter_precedence() {
        let query = BrowseQuery {
            filters: Some("IsUnplayed,IsFavorite".into()),
            ..Default::default()
        };
        assert_eq!(browse_requested_is_played(&query), Some(false));
        assert_eq!(browse_requested_is_favorite(&query), Some(true));

        let direct_value_wins = BrowseQuery {
            is_played: Some(false),
            filters: Some("IsPlayed".into()),
            ..Default::default()
        };
        assert_eq!(browse_requested_is_played(&direct_value_wins), Some(false));
    }

    #[test]
    fn show_browse_sort_options_keep_emby_episode_defaults() {
        assert_eq!(
            show_sort_options(&BrowseQuery {
                sort_order: Some("Descending".into()),
                ..Default::default()
            }),
            ("ParentIndexNumber".into(), "Ascending".into())
        );
        assert_eq!(
            show_sort_options(&BrowseQuery {
                sort_by: Some("IndexNumber".into()),
                sort_order: Some("Descending".into()),
                ..Default::default()
            }),
            ("IndexNumber".into(), "Descending".into())
        );
        assert_eq!(
            show_sort_options(&BrowseQuery {
                sort_by: Some("ParentIndexNumber,IndexNumber".into()),
                sort_order: Some("Descending".into()),
                ..Default::default()
            }),
            ("ParentIndexNumber".into(), "Descending".into())
        );
        assert_eq!(
            show_sort_options(&BrowseQuery {
                sort_by: Some("SortName".into()),
                sort_order: Some("Descending".into()),
                ..Default::default()
            }),
            ("ParentIndexNumber".into(), "Ascending".into())
        );
    }
}
