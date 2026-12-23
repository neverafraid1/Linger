//! PlaylistService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{is_well_formed_media_id, parse_media_id};
use crate::routes::access::visible_library_ids;
use crate::routes::items::{
    ItemProjection, attach_tv_folder_metadata_for_projection, attach_user_data_to_items,
    project_item_dto_with_image_options, row_to_dto_with_server_id,
};
use crate::state::ApiState;
use emby_dto::misc::{AddToPlaylistResult, PlaylistCreationResult};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Playlists", post(create_playlist))
        .route("/Playlists/{id}/InstantMix", get(get_playlist_instant_mix))
        .route(
            "/Playlists/{id}/Items",
            get(get_playlist_items)
                .post(add_playlist_items)
                .delete(remove_playlist_items),
        )
        .route(
            "/Playlists/{id}/Items/Delete",
            post(remove_playlist_items_post),
        )
        .route(
            "/Playlists/{id}/Items/{item_id}/Move/{new_index}",
            post(move_playlist_item),
        )
        .route(
            "/Playlists/{id}/AddToPlaylistInfo",
            get(get_add_to_playlist_info),
        )
}

async fn get_playlist_instant_mix(Path(id): Path<String>) -> AppResult<impl IntoResponse> {
    if !is_well_formed_media_id(&id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    // See /Items/{Id}/InstantMix: an unknown but well-formed ID is not an
    // error when no mix provider returns candidates.
    Ok(Json(json!({ "Items": [], "TotalRecordCount": 0 })))
}

fn parse_playlist_id(id: &str) -> AppResult<i64> {
    if !is_well_formed_media_id(id) {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        });
    }
    parse_media_id(id).ok_or_else(|| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    })
}

async fn require_playlist_access(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: i64,
) -> AppResult<emby_db::models::PlaylistRow> {
    let row = emby_db::repo::playlists::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        })?;
    if !auth.is_admin && auth.user_id != row.user_id {
        return Err(AppError::Forbidden(
            "Cannot access another user's playlist".into(),
        ));
    }
    Ok(row)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct CreatePlaylistQuery {
    name: Option<String>,
    ids: Option<String>,
    user_id: Option<String>,
    media_type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct CreatePlaylistBody {
    name: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::resource_ids::deserialize_opt_media_id_vec"
    )]
    ids: Option<Vec<String>>,
    user_id: Option<String>,
    media_type: Option<String>,
}

async fn create_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<CreatePlaylistQuery>,
    body: Option<Json<CreatePlaylistBody>>,
) -> AppResult<impl IntoResponse> {
    let body = body.map(|Json(value)| value).unwrap_or_default();
    let name = query
        .name
        .or(body.name)
        .ok_or_else(|| AppError::ValidationError("Name is required".into()))?;
    let user_id_value = query.user_id.or(body.user_id);
    let user_id = match user_id_value.as_deref() {
        Some(value) => Uuid::parse_str(value)
            .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?,
        None => auth.user_id,
    };
    if !auth.is_admin && user_id != auth.user_id {
        return Err(AppError::Forbidden(
            "Cannot create another user's playlist".into(),
        ));
    }

    let ids = query.ids.or_else(|| body.ids.map(|vals| vals.join(",")));
    let item_ids = expand_playlist_item_ids(
        &state,
        auth.user_id,
        &parse_playlist_item_ids(&state, ids.as_deref()).await?,
    )
    .await?;
    let media_type = query.media_type.or(body.media_type);
    let (id, item_added_count) = emby_db::repo::playlists::insert_with_items(
        &state.db,
        &name,
        user_id,
        media_type.as_deref(),
        &item_ids,
    )
    .await?;
    state.invalidate_media_read_cache().await;

    Ok(Json(PlaylistCreationResult {
        id: id.to_string(),
        name,
        item_added_count,
    }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaylistItemsQuery {
    user_id: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_index: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    limit: Option<i64>,
    fields: Option<String>,
    enable_images: Option<bool>,
    enable_user_data: Option<bool>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    image_type_limit: Option<i32>,
    enable_image_types: Option<String>,
}

async fn get_playlist_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<PlaylistItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_playlist_id(&id)?;
    require_playlist_access(&state, &auth, uid).await?;
    let requested_user_id = if let Some(user_id) = q.user_id.as_deref() {
        let user_id = Uuid::parse_str(user_id)
            .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
        if !auth.is_admin && user_id != auth.user_id {
            return Err(AppError::Forbidden(
                "Cannot request another user's item data".into(),
            ));
        }
        Some(user_id)
    } else {
        None
    };
    let start = q.start_index.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(i64::MAX).max(0);
    let visibility_user_id = requested_user_id.unwrap_or(auth.user_id);
    let access = crate::routes::access::UserAccessContext::load(&state, visibility_user_id).await?;
    let entries = emby_db::repo::playlists::get_visible_items_page(
        &state.db,
        uid,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        start,
        limit,
    )
    .await?;
    let total = if let Some(entry) = entries.first() {
        entry.total_record_count.try_into().unwrap_or(i32::MAX)
    } else {
        let total: i64 = emby_db::repo::playlists::get_visible_item_count(
            &state.db,
            uid,
            &access.visible_library_ids,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?
        .max(0);
        // Emby keeps the count for Limit=0, but an ordinary page past the
        // end is represented as an empty result with a zero count.
        if limit > 0 && start >= total {
            0
        } else {
            total.try_into().unwrap_or(i32::MAX)
        }
    };
    let item_ids: Vec<i64> = entries.iter().map(|entry| entry.item_id).collect();
    let rows_by_id: HashMap<i64, _> = emby_db::repo::items::get_by_ids(&state.db, &item_ids)
        .await?
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    let server_id = state.config.server_id.as_str();
    let mut entry_dtos = entries
        .into_iter()
        .filter_map(|entry| {
            rows_by_id.get(&entry.item_id).cloned().map(|row| {
                (
                    entry.entry_id.to_string(),
                    row_to_dto_with_server_id(row, Some(server_id)),
                )
            })
        })
        .collect::<Vec<_>>();
    let mut dtos: Vec<_> = entry_dtos.iter().map(|(_, dto)| dto.clone()).collect();
    attach_tv_folder_metadata_for_projection(
        &state,
        &mut dtos,
        ItemProjection::Browse,
        q.fields.as_deref(),
        q.enable_images,
    )
    .await?;
    if q.enable_user_data != Some(false)
        && let Some(user_id) = requested_user_id
    {
        attach_user_data_to_items(&state, &mut dtos, user_id).await?;
    }
    let dtos: Vec<Value> = entry_dtos
        .drain(..)
        .zip(dtos)
        .map(|((entry_id, _), dto)| {
            let run_time_ticks = dto.run_time_ticks;
            let container = dto.container.clone();
            let mut projected = project_item_dto_with_image_options(
                dto,
                ItemProjection::Browse,
                q.fields.as_deref(),
                q.enable_images,
                q.enable_image_types.as_deref(),
                q.image_type_limit,
            );
            if let Some(item) = projected.as_object_mut() {
                item.insert("PlaylistItemId".into(), json!(entry_id));
                if let Some(run_time_ticks) = run_time_ticks {
                    item.insert("RunTimeTicks".into(), json!(run_time_ticks));
                }
                if let Some(container) = container {
                    item.insert("Container".into(), json!(container));
                }
            }
            projected
        })
        .collect();
    Ok(Json(json!({
        "Items": dtos,
        "TotalRecordCount": total
    })))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct AddItemsQuery {
    ids: Option<String>,
    user_id: Option<String>,
}

async fn add_playlist_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<AddItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_playlist_id(&id)?;
    let playlist = require_playlist_access(&state, &auth, uid).await?;
    let item_added_count = if let Some(ids_str) = q.ids.as_deref() {
        let item_ids = expand_playlist_item_ids(
            &state,
            auth.user_id,
            &parse_playlist_item_ids(&state, Some(ids_str)).await?,
        )
        .await?;
        let added = emby_db::repo::playlists::add_items(&state.db, uid, &item_ids).await?;
        state.invalidate_media_read_cache().await;
        added
    } else {
        0
    };
    Ok(Json(AddToPlaylistResult {
        id: playlist.id.to_string(),
        item_added_count,
    }))
}

/// Emby stores playable children when a TV folder is added to a video
/// playlist: adding a series means every episode; adding a season means that
/// season's episodes. The response count reports the expanded entries.
async fn expand_playlist_item_ids(
    state: &ApiState,
    user_id: Uuid,
    item_ids: &[i64],
) -> AppResult<Vec<i64>> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Playlist writes often add many selected items at once.  Validate that
    // batch with one item lookup and one visibility lookup instead of doing
    // the same two reads for every requested ID.  Keep input order and the
    // single-item NotFound wording exactly as before.
    let rows = emby_db::repo::items::get_by_ids(&state.db, item_ids).await?;
    let rows_by_id: HashMap<i64, _> = rows.into_iter().map(|row| (row.id, row)).collect();
    let visible_libraries: HashSet<i64> = visible_library_ids(state, user_id)
        .await?
        .into_iter()
        .collect();
    let mut requested_items = Vec::with_capacity(item_ids.len());
    for item_id in item_ids {
        let item = rows_by_id
            .get(item_id)
            .cloned()
            .filter(|item| visible_libraries.contains(&item.library_id))
            .ok_or_else(|| AppError::NotFound(format!("Item {item_id} not found")))?;
        requested_items.push(item);
    }

    let series_ids: Vec<i64> = requested_items
        .iter()
        .filter(|item| item.r#type == "Series")
        .map(|item| item.id)
        .collect();
    let season_ids: Vec<i64> = requested_items
        .iter()
        .filter(|item| item.r#type == "Season")
        .map(|item| item.id)
        .collect();
    let series_children =
        emby_db::repo::items::get_episode_ids_by_series(&state.db, &series_ids).await?;
    let season_children =
        emby_db::repo::items::get_episode_ids_by_seasons(&state.db, &season_ids).await?;

    let mut expanded = Vec::new();
    for item in requested_items {
        match item.r#type.as_str() {
            "Series" => {
                expanded.extend(series_children.get(&item.id).into_iter().flatten().copied())
            }
            "Season" => {
                expanded.extend(season_children.get(&item.id).into_iter().flatten().copied())
            }
            _ => expanded.push(item.id),
        };
    }
    Ok(expanded)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct RemoveItemsQuery {
    entry_ids: Option<String>,
}

async fn remove_playlist_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<RemoveItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_playlist_id(&id)?;
    require_playlist_access(&state, &auth, uid).await?;
    if let Some(ids_str) = q.entry_ids.as_deref() {
        let entry_ids = parse_entry_id_list(Some(ids_str))?;
        emby_db::repo::playlists::remove_entries(&state.db, uid, &entry_ids).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_playlist_items_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<RemoveItemsQuery>,
    body: axum::body::Bytes,
) -> AppResult<impl IntoResponse> {
    let body_json: Option<Value> = if body.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(&body).map_err(|error| {
            AppError::ValidationError(format!("Invalid playlist delete payload: {error}"))
        })?)
    };
    let extract_id_csv = |val: &Value| -> Option<String> {
        if let Some(arr) = val.as_array() {
            Some(
                arr.iter()
                    .filter_map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .or_else(|| value.as_i64().map(|v| v.to_string()))
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            )
        } else {
            val.as_str()
                .map(String::from)
                .or_else(|| val.as_i64().map(|v| v.to_string()))
        }
    };
    let body_entry_ids = body_json.as_ref().and_then(|body| {
        body.get("EntryIds")
            .and_then(extract_id_csv)
            .or_else(|| body.get("Ids").and_then(extract_id_csv))
    });
    let entry_ids = q
        .entry_ids
        .filter(|s| !s.trim().is_empty())
        .or(body_entry_ids);

    remove_playlist_items(
        State(state),
        Extension(auth),
        Path(id),
        Query(RemoveItemsQuery { entry_ids }),
    )
    .await
}

/// Reorder visible playlist entries while keeping every hidden / offline entry
/// pinned at its exact persisted slot index.
fn reorder_visible_playlist_entries(
    all_entry_ids: &[i64],
    visible_entry_ids: &[i64],
    moving_entry_id: i64,
    new_visible_index: i32,
) -> Option<Vec<i64>> {
    let vis_from = visible_entry_ids
        .iter()
        .position(|id| *id == moving_entry_id)?;
    let vis_to = (new_visible_index.max(0) as usize).min(visible_entry_ids.len().saturating_sub(1));
    if vis_from == vis_to {
        return None;
    }

    let visible_set: std::collections::HashSet<i64> = visible_entry_ids.iter().copied().collect();
    let mut visible_slots = Vec::with_capacity(visible_entry_ids.len());
    let mut visible_ordered = Vec::with_capacity(visible_entry_ids.len());
    for (slot_idx, &entry_id) in all_entry_ids.iter().enumerate() {
        if visible_set.contains(&entry_id) {
            visible_slots.push(slot_idx);
            visible_ordered.push(entry_id);
        }
    }
    let current_pos = visible_ordered
        .iter()
        .position(|id| *id == moving_entry_id)?;
    let target_pos = vis_to.min(visible_ordered.len().saturating_sub(1));
    if current_pos == target_pos {
        return None;
    }
    let moved = visible_ordered.remove(current_pos);
    visible_ordered.insert(target_pos, moved);

    let mut reordered = all_entry_ids.to_vec();
    for (slot_idx, entry_id) in visible_slots.into_iter().zip(visible_ordered) {
        reordered[slot_idx] = entry_id;
    }
    Some(reordered)
}

async fn move_playlist_item(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, item_id, new_index)): Path<(String, String, i32)>,
) -> AppResult<impl IntoResponse> {
    let playlist_id = parse_playlist_id(&id)?;
    let entry_id = item_id
        .parse::<i64>()
        .map_err(|_| AppError::ValidationError("Invalid playlist item ID".into()))?;
    require_playlist_access(&state, &auth, playlist_id).await?;

    // Map the client's visible index onto the full persisted playlist order,
    // refilling only visible slots so temporarily offline or restricted entries
    // stay anchored at their original slots.
    let all_items = emby_db::repo::playlists::get_items(&state.db, playlist_id).await?;
    let access = crate::routes::access::UserAccessContext::load(&state, auth.user_id).await?;
    let visible_entries = emby_db::repo::playlists::get_visible_items_page(
        &state.db,
        playlist_id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        0,
        i64::try_from(all_items.len()).unwrap_or(i64::MAX),
    )
    .await?;
    let all_ids: Vec<i64> = all_items.iter().map(|item| item.entry_id).collect();
    let visible_ids: Vec<i64> = visible_entries.into_iter().map(|e| e.entry_id).collect();

    if let Some(reordered) =
        reorder_visible_playlist_entries(&all_ids, &visible_ids, entry_id, new_index)
    {
        emby_db::repo::playlists::reorder_entries(&state.db, playlist_id, &reordered).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn parse_playlist_item_ids(state: &ApiState, value: Option<&str>) -> AppResult<Vec<i64>> {
    let mut requested = Vec::new();
    for raw in value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        if !is_well_formed_media_id(raw) {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            });
        }
        if let Some(id) = parse_media_id(raw) {
            requested.push(id);
        }
    }
    if requested.is_empty() {
        return Ok(Vec::new());
    }

    // Playlist items must be playable media. Filtering against existing
    // `media_versions` avoids probing unrelated namespaces and preserves
    // Emby's unknown-ID no-op behavior.
    let mut unique = requested.clone();
    unique.sort_unstable();
    unique.dedup();
    let existing: HashSet<i64> = emby_db::repo::items::get_by_ids(&state.db, &unique)
        .await?
        .into_iter()
        .map(|item| item.id)
        .collect();
    Ok(requested
        .into_iter()
        .filter(|id| existing.contains(id))
        .collect())
}

fn parse_entry_id_list(value: Option<&str>) -> AppResult<Vec<i64>> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value.parse::<i64>().map_err(|_| {
                AppError::ValidationError(format!("Invalid playlist item ID: {value}"))
            })
        })
        .collect()
}

async fn get_add_to_playlist_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<AddToPlaylistInfoQuery>,
) -> AppResult<impl IntoResponse> {
    let playlist_id = parse_playlist_id(&id)?;
    require_playlist_access(&state, &auth, playlist_id).await?;

    let entries = emby_db::repo::playlists::get_items(&state.db, playlist_id).await?;
    let existing_keys: std::collections::HashSet<String> =
        entries.into_iter().map(|entry| entry.data_key).collect();
    let requested_item_ids = parse_playlist_item_ids(&state, query.ids.as_deref()).await?;
    let expanded_item_ids =
        expand_playlist_item_ids(&state, auth.user_id, &requested_item_ids).await?;
    let key_map =
        emby_db::repo::items::user_data_keys_for_versions(&state.db, &expanded_item_ids).await?;
    let expanded_keys: Vec<String> = expanded_item_ids
        .iter()
        .filter_map(|id| key_map.get(id).cloned())
        .collect();
    Ok(Json(add_to_playlist_info(&expanded_keys, &existing_keys)))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct AddToPlaylistInfoQuery {
    ids: Option<String>,
}

fn add_to_playlist_info(
    requested_keys: &[String],
    existing_keys: &std::collections::HashSet<String>,
) -> Value {
    let contains_duplicates = requested_keys
        .iter()
        .any(|data_key| existing_keys.contains(data_key));
    json!({
        "ContainsDuplicates": contains_duplicates,
        "ItemCount": requested_keys.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::{add_to_playlist_info, parse_entry_id_list, reorder_visible_playlist_entries};
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn playlist_entry_ids_are_numeric_and_keep_occurrences_distinct() {
        assert_eq!(parse_entry_id_list(Some("1,2,9")).unwrap(), vec![1, 2, 9]);
        assert!(parse_entry_id_list(Some("not-an-entry-id")).is_err());
    }

    #[test]
    fn visible_playlist_reorder_pins_all_hidden_slots_across_all_small_permutations() {
        // Explicit middle-offline example: [A(1), X_offline(2), B(3)] -> move A to visible index 1
        let moved = reorder_visible_playlist_entries(&[1, 2, 3], &[1, 3], 1, 1).unwrap();
        assert_eq!(moved, vec![3, 2, 1]);

        // Exhaustively verify all 702 non-trivial visible moves for lengths 2..=6:
        // every visible order matches remove/insert AND every hidden slot stays pinned!
        let mut checked = 0usize;
        for len in 2usize..=6 {
            let all: Vec<i64> = (1..=len as i64).collect();
            for mask in 1usize..(1usize << len) {
                let visible: Vec<i64> = (0..len)
                    .filter(|bit| (mask & (1 << bit)) != 0)
                    .map(|bit| all[bit])
                    .collect();
                if visible.len() < 2 {
                    continue;
                }
                for from in 0..visible.len() {
                    for to in 0..visible.len() {
                        if from == to {
                            assert!(
                                reorder_visible_playlist_entries(
                                    &all,
                                    &visible,
                                    visible[from],
                                    to as i32
                                )
                                .is_none()
                            );
                            continue;
                        }
                        let reordered = reorder_visible_playlist_entries(
                            &all,
                            &visible,
                            visible[from],
                            to as i32,
                        )
                        .expect("distinct visible indices must produce reordered list");
                        // Every hidden entry remains at its exact original slot index.
                        for (idx, &entry) in all.iter().enumerate() {
                            if (mask & (1 << idx)) == 0 {
                                assert_eq!(reordered[idx], entry);
                            }
                        }
                        // Visible subsequence matches expected move.
                        let mut expected_vis = visible.clone();
                        let item = expected_vis.remove(from);
                        expected_vis.insert(to, item);
                        let actual_vis: Vec<i64> = reordered
                            .iter()
                            .copied()
                            .filter(|id| visible.contains(id))
                            .collect();
                        assert_eq!(actual_vis, expected_vis);
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 702);
    }

    #[test]
    fn add_to_playlist_info_matches_emby_duplicate_and_count_rules() {
        let first = "movie:tmdb:27205".to_string();
        let second = "movie:tmdb:157336".to_string();
        let existing = HashSet::from([first.clone()]);

        assert_eq!(
            add_to_playlist_info(std::slice::from_ref(&first), &existing),
            json!({ "ContainsDuplicates": true, "ItemCount": 1 })
        );
        assert_eq!(
            add_to_playlist_info(std::slice::from_ref(&second), &existing),
            json!({ "ContainsDuplicates": false, "ItemCount": 1 })
        );
        assert_eq!(
            add_to_playlist_info(&[first, second], &existing),
            json!({ "ContainsDuplicates": true, "ItemCount": 2 })
        );
        assert_eq!(
            add_to_playlist_info(&[], &existing),
            json!({ "ContainsDuplicates": false, "ItemCount": 0 })
        );
    }
}
