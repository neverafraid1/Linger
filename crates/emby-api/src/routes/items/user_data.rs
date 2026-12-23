//! UserData attachment, favorites, ratings, HideFromResume, and download capability policy.

use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use emby_core::error::{AppError, AppResult};
use emby_dto::base_item::BaseItemDto;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::hierarchy::visible_collection_count;
use super::query::parse_item_resource_id;
use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::require_item_access;
use crate::routes::library::emby_date;
use crate::state::ApiState;

pub fn default_user_data_json() -> serde_json::Value {
    json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": 0,
        "IsFavorite": false,
        "Played": false,
    })
}

pub(super) fn collection_user_data(is_favorite: bool) -> serde_json::Value {
    json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": 0,
        "IsFavorite": is_favorite,
        "Played": false,
    })
}

pub fn user_data_json(
    ud: &emby_db::models::UserItemDataRow,
    runtime_ticks: Option<i64>,
) -> serde_json::Value {
    let mut value = json!({
        "PlaybackPositionTicks": ud.playback_position_ticks,
        "PlayCount": ud.play_count,
        "IsFavorite": ud.is_favorite,
        "Played": ud.played,
    });
    if let Some(last_played_date) = ud.last_played_date {
        value["LastPlayedDate"] = json!(emby_date(last_played_date));
    }
    if let Some(played_percentage) = played_percentage(ud.playback_position_ticks, runtime_ticks) {
        value["PlayedPercentage"] = if played_percentage.fract() == 0.0 {
            json!(played_percentage as i64)
        } else {
            json!(played_percentage)
        };
    }
    value
}

pub fn played_percentage(position_ticks: i64, runtime_ticks: Option<i64>) -> Option<f64> {
    let runtime_ticks = runtime_ticks.filter(|ticks| *ticks > 0)?;
    (position_ticks > 0).then(|| position_ticks as f64 / runtime_ticks as f64 * 100.0)
}

pub async fn attach_user_data(
    state: &ApiState,
    dto: &mut BaseItemDto,
    user_id: Uuid,
) -> AppResult<()> {
    let downloads_allowed =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableContentDownloading")
            .await?
            .is_none();
    attach_user_data_with_capabilities(state, dto, user_id, downloads_allowed).await
}

pub(super) async fn attach_user_data_with_capabilities(
    state: &ApiState,
    dto: &mut BaseItemDto,
    user_id: Uuid,
    downloads_allowed: bool,
) -> AppResult<()> {
    let Some(public_id) = dto.id.as_deref() else {
        return Ok(());
    };
    let item_id =
        crate::middleware::public_ids::resolve_media_resource_id_cached(&state.inner, public_id)
            .await?;
    if item_id.is_none() {
        if let Ok(person_public_id) = public_id.parse::<i64>()
            && let Some(person) =
                emby_db::repo::people::get_by_public_id(&state.db, person_public_id).await?
        {
            dto.user_data = Some(json!({
                "PlaybackPositionTicks": 0,
                "PlayCount": 0,
                "IsFavorite": emby_db::repo::people::is_favorite(&state.db, user_id, person.id).await?,
                "Played": false,
            }));
        }
        return Ok(());
    }
    let item_id = item_id.expect("checked above");
    attach_user_data_for_item_id(state, dto, user_id, item_id, downloads_allowed).await
}

/// Attach user-scoped state when the caller already resolved the internal
/// media-version ID.  Detail routes have this ID after their access check, so
/// resolving the public DTO ID again would add an otherwise redundant query.
pub(super) async fn attach_user_data_for_item_id(
    state: &ApiState,
    dto: &mut BaseItemDto,
    user_id: Uuid,
    item_id: Uuid,
    downloads_allowed: bool,
) -> AppResult<()> {
    dto.user_data = Some(
        emby_db::repo::playstate::get(&state.db, user_id, item_id)
            .await?
            .map(|ud| user_data_json(&ud, dto.run_time_ticks))
            .unwrap_or_else(default_user_data_json),
    );
    apply_download_capability(dto, downloads_allowed);
    Ok(())
}

pub async fn attach_user_data_to_items(
    state: &ApiState,
    items: &mut [BaseItemDto],
    user_id: Uuid,
) -> AppResult<()> {
    let downloads_allowed =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableContentDownloading")
            .await?
            .is_none();

    let mut public_ids: Vec<i64> = items
        .iter()
        .filter_map(|item| item.id.as_deref()?.parse().ok())
        .collect();
    public_ids.sort_unstable();
    public_ids.dedup();
    let user_data =
        emby_db::repo::playstate::get_for_user_and_public_ids(&state.db, user_id, &public_ids)
            .await?;
    let has_people = items
        .iter()
        .any(|item| item.item_type.as_deref() == Some("Person"));
    let person_favorites = if has_people {
        emby_db::repo::people::favorite_public_ids(&state.db, user_id, &public_ids).await?
    } else {
        std::collections::HashSet::new()
    };

    for item in items {
        let item_user_data = item
            .id
            .as_deref()
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| user_data.get(&id));
        let is_person = item.item_type.as_deref() == Some("Person");
        item.user_data = Some(item_user_data.map(|data| user_data_json(data, item.run_time_ticks)).unwrap_or_else(|| {
            if is_person {
                json!({
                    "PlaybackPositionTicks": 0,
                    "PlayCount": 0,
                    "IsFavorite": item.id.as_deref().and_then(|id| id.parse::<i64>().ok()).is_some_and(|id| person_favorites.contains(&id)),
                    "Played": false,
                })
            } else {
                default_user_data_json()
            }
        }));
        apply_download_capability(item, downloads_allowed);
    }
    Ok(())
}

/// Applies user-scoped item capabilities even when a caller explicitly omits
/// `UserData`. Emby still exposes `CanDownload` according to policy in that
/// projection mode.
pub async fn apply_user_download_policy_to_items(
    state: &ApiState,
    items: &mut [BaseItemDto],
    user_id: Uuid,
) -> AppResult<()> {
    let downloads_allowed =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableContentDownloading")
            .await?
            .is_none();
    for item in items {
        apply_download_capability(item, downloads_allowed);
    }
    Ok(())
}

pub(super) fn apply_download_capability(dto: &mut BaseItemDto, downloads_allowed: bool) {
    if !downloads_allowed {
        dto.can_download = Some(false);
    }
}

pub(super) async fn favorite_get_not_found(
    Path((user_id, item_id)): Path<(String, String)>,
) -> Response {
    AppError::PlainText {
        status: StatusCode::NOT_FOUND,
        message: format!("找不到文件 “/Users/{user_id}/FavoriteItems/{item_id}” 。"),
    }
    .into_response()
}

pub(super) enum FavoriteResource {
    Media(Uuid),
    Person(emby_db::repo::people::PersonRow),
    Collection(emby_db::models::CollectionRow),
}

pub(super) async fn resolve_favorite_resource(
    state: &ApiState,
    user_id: Uuid,
    is_admin: bool,
    id: &str,
) -> AppResult<FavoriteResource> {
    // Public media and person IDs share a sequence. Resolve a Person first:
    // it avoids treating a person UUID as a media UUID and keeps the route
    // usable for databases created before that global sequence migration.
    if let Ok(public_id) = id.parse::<i64>() {
        let access = crate::routes::access::UserAccessContext::load(state, user_id).await?;
        if let Some(person) = emby_db::repo::people::get_by_public_id_in_libraries(
            &state.db,
            public_id,
            &access.visible_library_ids,
            access.visibility_policy(),
        )
        .await?
        {
            return Ok(FavoriteResource::Person(person));
        }
    }
    let item_id = parse_item_resource_id(state, id).await?;
    if let Some(collection) = emby_db::repo::collections::get_by_id(&state.db, item_id).await? {
        // Reuse the normal BoxSet visibility rules so a direct favourite
        // request cannot disclose or pin a collection the user cannot browse,
        // while still allowing administrators to favourite empty BoxSets they
        // can browse.
        let count =
            visible_collection_count(state, user_id, is_admin, None, &[collection.id]).await?;
        if count == 0 {
            return Err(AppError::NotFound(format!("Item {id} not found")));
        }
        return Ok(FavoriteResource::Collection(collection));
    }
    require_item_access(state, user_id, item_id).await?;
    Ok(FavoriteResource::Media(item_id))
}

pub(super) fn person_favorite_user_data(is_favorite: bool) -> Value {
    json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": 0,
        "IsFavorite": is_favorite,
        "Played": false,
    })
}

pub(super) async fn mark_favorite(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    let resource = resolve_favorite_resource(&state, user_id, auth.is_admin, &id_str).await?;
    let result = match resource {
        FavoriteResource::Media(item_id) => {
            emby_db::repo::playstate::set_favorite(&state.db, user_id, item_id, true).await?;
            state
                .inner
                .emit_webhook(emby_core::webhook::WebhookEvent::ItemUserData {
                    kind: emby_core::webhook::ItemUserDataWebhookKind::Rate,
                    user_id,
                    item_id,
                    library_id: None,
                    device_id: auth.device_id.clone(),
                    is_favorite: Some(true),
                });
            state
                .inner
                .emit_scrobble(emby_core::scrobble::ScrobbleEvent::FavoriteChanged {
                    user_id,
                    item_id,
                    library_id: None,
                    is_favorite: true,
                });
            Json(
                crate::routes::sessions::build_user_item_data_json(&state, user_id, item_id)
                    .await?,
            )
        }
        FavoriteResource::Person(person) => {
            emby_db::repo::people::set_favorite(&state.db, user_id, person.id, true).await?;
            Json(person_favorite_user_data(true))
        }
        FavoriteResource::Collection(collection) => {
            emby_db::repo::collections::set_favorite(&state.db, user_id, collection.id, true)
                .await?;
            Json(collection_user_data(true))
        }
    };
    state.invalidate_user_media_read_cache(user_id).await;
    Ok(result)
}

pub(super) async fn unmark_favorite(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    let resource = resolve_favorite_resource(&state, user_id, auth.is_admin, &id_str).await?;
    let result = match resource {
        FavoriteResource::Media(item_id) => {
            emby_db::repo::playstate::set_favorite(&state.db, user_id, item_id, false).await?;
            state
                .inner
                .emit_webhook(emby_core::webhook::WebhookEvent::ItemUserData {
                    kind: emby_core::webhook::ItemUserDataWebhookKind::Rate,
                    user_id,
                    item_id,
                    library_id: None,
                    device_id: auth.device_id.clone(),
                    is_favorite: Some(false),
                });
            state
                .inner
                .emit_scrobble(emby_core::scrobble::ScrobbleEvent::FavoriteChanged {
                    user_id,
                    item_id,
                    library_id: None,
                    is_favorite: false,
                });
            Json(
                crate::routes::sessions::build_user_item_data_json(&state, user_id, item_id)
                    .await?,
            )
        }
        FavoriteResource::Person(person) => {
            emby_db::repo::people::set_favorite(&state.db, user_id, person.id, false).await?;
            Json(person_favorite_user_data(false))
        }
        FavoriteResource::Collection(collection) => {
            emby_db::repo::collections::set_favorite(&state.db, user_id, collection.id, false)
                .await?;
            Json(collection_user_data(false))
        }
    };
    state.invalidate_user_media_read_cache(user_id).await;
    Ok(result)
}

pub(super) async fn unmark_favorite_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    unmark_favorite(State(state), Extension(auth), Path((user_id_str, id_str))).await
}

// ── 隐藏/评分 ─────────────────────────────────────────────────

#[derive(Deserialize, Default)]
pub(super) struct HideFromResumeQuery {
    #[serde(rename = "Hide")]
    pub(super) hide: Option<String>,
}

pub(super) fn parse_hide_from_resume(value: Option<&str>) -> AppResult<bool> {
    match value {
        None => Ok(false),
        Some(value) if value.eq_ignore_ascii_case("true") => Ok(true),
        Some(value) if value.eq_ignore_ascii_case("false") => Ok(false),
        Some(value) => Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("String '{value}' was not recognized as a valid Boolean."),
        }),
    }
}

pub(super) async fn hide_from_resume(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(query): Query<HideFromResumeQuery>,
) -> AppResult<impl IntoResponse> {
    let hide = parse_hide_from_resume(query.hide.as_deref())?;
    // A user token always updates the authenticated user. The reference
    // endpoint ignores the URI UserId in that case, even when it is malformed.
    let user_id = if auth.is_admin {
        let user_id = Uuid::parse_str(&user_id_str).map_err(|_| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        })?;
        if emby_db::repo::users::get_by_id(&state.db, user_id)
            .await?
            .is_none()
        {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Object reference not set to an instance of an object.".into(),
            });
        }
        user_id
    } else {
        auth.user_id
    };
    let item_id =
        crate::middleware::public_ids::resolve_media_resource_id_cached(&state.inner, &id_str)
            .await?
            .ok_or_else(|| AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "Unrecognized Guid format.".into(),
            })?;
    let item = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        })?;
    if !auth.is_admin
        && !crate::routes::access::can_access_library(&state, user_id, item.library_id).await?
    {
        return Err(AppError::NotFound(format!("Item {item_id} not found")));
    }
    emby_db::repo::playstate::set_hide_from_resume(&state.db, user_id, item_id, hide).await?;
    state.invalidate_user_media_read_cache(user_id).await;
    Ok(Json(
        crate::routes::sessions::build_user_item_data_json(&state, user_id, item_id).await?,
    ))
}

pub(super) async fn update_item_rating(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let item_id = parse_item_resource_id(&state, &id_str).await?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    require_item_access(&state, user_id, item_id).await?;
    // The stock server accepts `Likes` but does not map it to favorites or
    // persist an exposed UserData rating in this endpoint.
    let _ = q;
    Ok(Json(
        crate::routes::sessions::build_user_item_data_json(&state, user_id, item_id).await?,
    ))
}

pub(super) async fn delete_item_rating(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let item_id = parse_item_resource_id(&state, &id_str).await?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    require_item_access(&state, user_id, item_id).await?;
    Ok(Json(
        crate::routes::sessions::build_user_item_data_json(&state, user_id, item_id).await?,
    ))
}
