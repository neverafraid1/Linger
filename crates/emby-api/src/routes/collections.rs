//! CollectionService route handlers.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, RawQuery, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use emby_core::error::{AppError, AppResult};
use serde::Deserialize;
use std::collections::HashSet;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::resolve_media_resource_id_cached;
use crate::routes::access::require_items_access;
use crate::state::ApiState;
use emby_dto::misc::CollectionCreationResult;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Collections", post(create_collection))
        .route(
            "/Collections/{id}/Items",
            post(add_collection_items).delete(remove_collection_items),
        )
        .route(
            "/Collections/{id}/Items/Delete",
            post(remove_collection_items_post),
        )
}

#[derive(Debug)]
struct CreateCollectionRequest {
    name: String,
    ids: Vec<String>,
    is_locked: bool,
}

async fn require_collection_owner(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: Uuid,
) -> AppResult<emby_db::models::CollectionRow> {
    let row = emby_db::repo::collections::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::NotFound("Collection not found".into()))?;
    if !auth.is_admin && row.user_id != Some(auth.user_id) {
        return Err(AppError::Forbidden(
            "Cannot manage another user's collection".into(),
        ));
    }
    Ok(row)
}

async fn create_collection(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    RawQuery(raw_query): RawQuery,
) -> AppResult<impl IntoResponse> {
    let request = parse_create_collection_request(raw_query.as_deref())?;
    let item_ids = resolve_collection_item_ids(&state, &request.ids).await?;
    require_items_access(&state, auth.user_id, &item_ids).await?;
    let id = emby_db::repo::collections::insert_with_items(
        &state.db,
        &request.name,
        (!auth.user_id.is_nil()).then_some(auth.user_id),
        &item_ids,
        request.is_locked,
    )
    .await?;
    state.invalidate_media_read_cache().await;
    let public_id = emby_db::repo::collections::get_by_id(&state.db, id)
        .await?
        .ok_or_else(|| AppError::InternalError("Collection disappeared after creation".into()))?
        .public_id;

    Ok(Json(CollectionCreationResult {
        id: Some(public_id.to_string()),
        name: Some(request.name),
    }))
}

fn parse_create_collection_request(raw_query: Option<&str>) -> AppResult<CreateCollectionRequest> {
    let name = crate::query::parse_emby_string_query_parameter(raw_query, "Name")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'name')".into(),
        })?;
    let ids = crate::query::parse_emby_string_query_parameter(raw_query, "Ids")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Err(collection_object_reference_error());
    }

    validate_collection_parent_id(
        crate::query::parse_emby_string_query_parameter(raw_query, "ParentId").as_deref(),
    )?;
    let is_locked = match crate::query::parse_emby_string_query_parameter(raw_query, "IsLocked") {
        None => false,
        Some(value) if value.eq_ignore_ascii_case("true") => true,
        Some(value) if value.eq_ignore_ascii_case("false") => false,
        Some(value) => {
            return Err(AppError::PlainText {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("String '{value}' was not recognized as a valid Boolean."),
            });
        }
    };

    Ok(CreateCollectionRequest {
        name,
        ids,
        is_locked,
    })
}

fn validate_collection_parent_id(value: Option<&str>) -> AppResult<()> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if value.parse::<i64>().is_ok() || Uuid::parse_str(value).is_ok() {
        return Ok(());
    }
    Err(collection_guid_error())
}

async fn resolve_collection_item_ids(state: &ApiState, values: &[String]) -> AppResult<Vec<Uuid>> {
    let mut ids = Vec::with_capacity(values.len());
    let mut seen = HashSet::with_capacity(values.len());
    for value in values {
        if value.parse::<i64>().is_ok_and(|value| value == 0) {
            continue;
        }
        if value.parse::<i64>().is_err() && Uuid::parse_str(value).is_err() {
            return Err(collection_guid_error());
        }
        let Some(item_id) = resolve_media_resource_id_cached(&state.inner, value).await? else {
            return Err(collection_object_reference_error());
        };
        if seen.insert(item_id) {
            ids.push(item_id);
        }
    }
    if ids.is_empty() {
        return Err(collection_object_reference_error());
    }
    Ok(ids)
}

fn collection_guid_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Unrecognized Guid format.".into(),
    }
}

fn collection_object_reference_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct CollectionItemsQuery {
    ids: Option<String>,
}

async fn add_collection_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<CollectionItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_collection_id(&state, &id).await?;
    require_collection_owner(&state, &auth, uid).await?;
    if let Some(ids_str) = q.ids.as_deref() {
        let item_ids = parse_item_ids(Some(ids_str))?;
        require_items_access(&state, auth.user_id, &item_ids).await?;
        emby_db::repo::collections::add_items(&state.db, uid, &item_ids).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_collection_items(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<CollectionItemsQuery>,
) -> AppResult<impl IntoResponse> {
    let uid = parse_collection_id(&state, &id).await?;
    require_collection_owner(&state, &auth, uid).await?;
    if let Some(ids_str) = q.ids.as_deref() {
        let item_ids = parse_item_ids(Some(ids_str))?;
        emby_db::repo::collections::remove_items(&state.db, uid, &item_ids).await?;
        state.invalidate_media_read_cache().await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_collection_items_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<CollectionItemsQuery>,
) -> AppResult<impl IntoResponse> {
    remove_collection_items(State(state), Extension(auth), Path(id), Query(q)).await
}

async fn parse_collection_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    resolve_media_resource_id_cached(&state.inner, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid collection ID".into()))
}

fn parse_item_ids(value: Option<&str>) -> AppResult<Vec<Uuid>> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            Uuid::parse_str(value)
                .map_err(|_| AppError::ValidationError(format!("Invalid item ID: {value}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        collection_guid_error, collection_object_reference_error, parse_create_collection_request,
    };
    use axum::http::StatusCode;
    use emby_core::error::AppError;

    fn assert_plain_error(error: AppError, status: StatusCode, message: &str) {
        match error {
            AppError::PlainText {
                status: actual_status,
                message: actual_message,
            } => {
                assert_eq!(actual_status, status);
                assert_eq!(actual_message, message);
            }
            other => panic!("expected plain-text Emby error, got {other:?}"),
        }
    }

    #[test]
    fn create_collection_joins_repeated_values_and_keeps_zero_as_a_candidate_for_resolution() {
        let request = parse_create_collection_request(Some(
            "Name=first&Name=second&Ids=42&Ids=42&Ids=0&ParentId=999&IsLocked=TRUE",
        ))
        .unwrap();

        assert_eq!(request.name, "first,second");
        assert_eq!(request.ids, ["42", "42", "0"]);
        assert!(request.is_locked);
    }

    #[test]
    fn create_collection_requires_at_least_one_non_empty_id_parameter() {
        let error = parse_create_collection_request(Some("Name=collection&Ids=")).unwrap_err();
        assert_plain_error(
            error,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Object reference not set to an instance of an object.",
        );
        assert_plain_error(
            collection_object_reference_error(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "Object reference not set to an instance of an object.",
        );
    }

    #[test]
    fn create_collection_uses_emby_plain_text_parameter_errors() {
        let error = parse_create_collection_request(Some("Ids=42")).unwrap_err();
        assert_plain_error(
            error,
            StatusCode::BAD_REQUEST,
            "Value cannot be null. (Parameter 'name')",
        );

        let error = parse_create_collection_request(Some("Name=collection&Ids=42&ParentId=wat"))
            .unwrap_err();
        assert_plain_error(
            error,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unrecognized Guid format.",
        );
        assert_plain_error(
            collection_guid_error(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unrecognized Guid format.",
        );

        let error = parse_create_collection_request(Some("Name=collection&Ids=42&IsLocked=wat"))
            .unwrap_err();
        assert_plain_error(
            error,
            StatusCode::INTERNAL_SERVER_ERROR,
            "String 'wat' was not recognized as a valid Boolean.",
        );
    }
}
