//! POST /Items/{id} metadata update handler and body field parsers.

use axum::{
    Json,
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use emby_core::error::{AppError, AppResult};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::state::ApiState;

// ── POST /Items/{id} — update item metadata ──────────────────

pub(super) async fn update_item_handler(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> AppResult<impl IntoResponse> {
    if !auth.is_admin {
        return Err(AppError::Forbidden("Admin access required".into()));
    }
    // Emby's unregistered /Items/SyncMediaInfo path falls through here. With
    // no JSON body it resolves the literal path as an item ID before body
    // validation, yielding its GUID-format error instead of HTTP 415.
    let Some(Json(body)) = body else {
        if id == "SyncMediaInfo" {
            return parse_update_item_resource_id(&state, &id)
                .await
                .map(|_| StatusCode::NO_CONTENT);
        }
        return Err(AppError::PlainText {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message: "Expected request with `Content-Type: application/json`".into(),
        });
    };
    if !body.is_object() {
        return Err(update_item_type_error(&body));
    }
    let uid = parse_update_item_resource_id(&state, &id).await?;
    let provider_ids = body.get("ProviderIds").filter(|value| value.is_object());
    if emby_db::repo::collections::get_by_id(&state.db, uid)
        .await?
        .is_some()
    {
        let name = body.get("Name").and_then(|value| value.as_str());
        let overview = body.get("Overview").and_then(|value| value.as_str());
        // Emby accepts LockData in the generic item-update DTO, but BoxSet
        // updates do not persist it through this endpoint.
        let lock_data = None;
        emby_db::repo::collections::update_manual_metadata(
            &state.db,
            uid,
            name,
            overview,
            body.get("Overview").is_some(),
            provider_ids,
            lock_data,
        )
        .await?;
        state.invalidate_media_read_cache().await;
        return Ok(StatusCode::NO_CONTENT);
    }
    emby_db::repo::items::get_by_id(&state.db, uid)
        .await?
        .ok_or_else(update_item_object_reference_error)?;
    let tagline = body
        .get("Tagline")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| {
            body.get("Taglines")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .find(|s| !s.is_empty())
                })
                .map(String::from)
        });
    let extra_data = extra_data_update_from_item_body(&body);
    let update = emby_db::repo::items::MediaItemUpdate {
        name: body.get("Name").and_then(|v| v.as_str()).map(String::from),
        original_title: body
            .get("OriginalTitle")
            .and_then(|v| v.as_str())
            .map(String::from),
        sort_name: body
            .get("SortName")
            .and_then(|v| v.as_str())
            .map(String::from),
        overview: body
            .get("Overview")
            .and_then(|v| v.as_str())
            .map(String::from),
        tagline,
        production_year: optional_i32_field(&body, "ProductionYear")?,
        clear_production_year: body.get("ProductionYear").is_some_and(Value::is_null),
        community_rating: body
            .get("CommunityRating")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        clear_community_rating: body.get("CommunityRating").is_some_and(Value::is_null),
        official_rating: body
            .get("OfficialRating")
            .and_then(|v| v.as_str())
            .map(String::from),
        premiere_date: body
            .get("PremiereDate")
            .and_then(|v| v.as_str())
            .and_then(parse_emby_datetime),
        end_date: body
            .get("EndDate")
            .and_then(|v| v.as_str())
            .and_then(parse_emby_datetime),
        run_time_ticks: body.get("RunTimeTicks").and_then(|v| v.as_i64()),
        index_number: optional_i32_field(&body, "IndexNumber")?,
        parent_index_number: optional_i32_field(&body, "ParentIndexNumber")?,
        genres: body.get("Genres").cloned(),
        studios: body.get("Studios").cloned(),
        people: body.get("People").cloned(),
        tags: body.get("Tags").cloned(),
        provider_ids: provider_ids.cloned(),
        replace_provider_ids: provider_ids.is_some(),
        external_urls: body.get("ExternalUrls").cloned(),
        remote_trailers: body.get("RemoteTrailers").cloned(),
        locked_fields: body.get("LockedFields").cloned(),
        extra_data,
        is_locked: body.get("LockData").and_then(Value::as_bool),
        ..Default::default()
    };
    let updated_id = emby_db::repo::items::update_metadata(&state.db, uid, &update).await?;
    if update.people.is_some() {
        emby_db::repo::people::materialize_item_credits(&state.db, updated_id).await?;
    }
    if let Some(updated_row) = emby_db::repo::items::get_by_id(&state.db, updated_id).await? {
        let _ =
            emby_db::repo::items::refresh_library_item_counts(&state.db, updated_row.library_id)
                .await;
    }
    state.invalidate_media_read_cache().await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn update_item_type_error(body: &Value) -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!(
            "Type definitions should start with a '{{', expecting serialized type 'UpdateItem', got string starting with: {body}"
        ),
    }
}

pub(super) async fn parse_update_item_resource_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    let resolved =
        crate::middleware::public_ids::resolve_media_resource_id_cached(&state.inner, id).await?;
    match resolved {
        Some(uid) => Ok(uid),
        None if id.parse::<i64>().is_ok() => Err(update_item_object_reference_error()),
        None => Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Unrecognized Guid format.".into(),
        }),
    }
}

pub(super) fn update_item_object_reference_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

pub(super) fn optional_i32_field(body: &Value, field: &str) -> AppResult<Option<i32>> {
    body.get(field)
        .and_then(Value::as_i64)
        .map(|value| {
            i32::try_from(value).map_err(|_| {
                AppError::ValidationError(format!("{field} is outside the supported range"))
            })
        })
        .transpose()
}

pub(super) fn parse_emby_datetime(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|dt| {
                    chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc)
                })
        })
}

pub(super) fn extra_data_update_from_item_body(body: &Value) -> Option<Value> {
    let mut object = Map::new();
    for key in [
        "SeriesName",
        "SeasonName",
        "Status",
        "PreferredMetadataLanguage",
        "PreferredMetadataCountryCode",
    ] {
        if let Some(value) = body.get(key) {
            object.insert(key.to_string(), value.clone());
        }
    }
    (!object.is_empty()).then_some(Value::Object(object))
}
