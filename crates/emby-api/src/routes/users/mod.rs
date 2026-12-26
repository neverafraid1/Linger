//! UserService route handlers.

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    webhook::{UserWebhookKind, WebhookEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::middleware::auth::{
    AuthenticatedUser, DEVICE_ACCESS_DENIED_MESSAGE, parse_emby_auth_headers,
    user_policy_allows_device,
};
use crate::resource_ids::{is_well_formed_media_id, parse_media_id};
use crate::routes::activity;
use crate::routes::library::emby_date;
use crate::state::ApiState;
use emby_dto::user::AuthenticateUserByName;

mod auth;
mod crud;
mod images;
mod policy;

#[cfg(test)]
mod tests;

use auth::*;
use crud::*;
use images::*;
use policy::*;

pub(crate) use crud::require_user_scope;
pub(crate) use policy::{default_user_configuration, default_user_policy, password_hash_for};

pub(crate) fn parse_user_uuid(value: &str) -> AppResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| AppError::ValidationError("Invalid user ID".into()))
}

pub(crate) fn emit_user_change(
    state: &ApiState,
    kind: UserWebhookKind,
    user_id: Uuid,
    user_name: String,
) {
    state.inner.emit_webhook(WebhookEvent::User {
        kind,
        user_id: Some(user_id),
        user_name,
        device_name: None,
        client_name: None,
        device_id: None,
        remote_end_point: None,
    });
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Users", get(get_users))
        .route("/Users/Public", get(get_public_users))
        .route("/Users/Query", get(query_users))
        .route("/Users/ItemAccess", get(get_user_item_access))
        .route("/Users/Prefixes", get(get_user_prefixes))
        .route("/Users/AuthenticateByName", post(authenticate_by_name))
        .route("/Users/ForgotPassword", post(forgot_password))
        .route(
            "/Users/ForgotPassword/Pin",
            post(redeem_forgot_password_pin),
        )
        .route("/Users/New", post(create_user))
        .route("/Linlang/Users", post(create_linlang_user))
        .route(
            "/Users/{user_id}",
            get(get_user).post(update_user).delete(delete_user),
        )
        // 兼容路径
        .route("/Users/{user_id}/Delete", post(delete_user))
        .route(
            "/Users/{user_id}/Authenticate",
            post(authenticate_user_by_id),
        )
        .route(
            "/Users/{user_id}/Connect/Link",
            post(connect_link_user).delete(connect_unlink_user),
        )
        .route(
            "/Users/{user_id}/Connect/Link/Delete",
            post(connect_unlink_user),
        )
        .route("/Users/{user_id}/Password", post(change_password))
        .route(
            "/Users/{user_id}/TrackSelections/{track_type}",
            axum::routing::delete(clear_track_selections),
        )
        .route(
            "/Users/{user_id}/TrackSelections/{track_type}/Delete",
            post(clear_track_selections),
        )
        .route(
            "/Users/{user_id}/TypedSettings/{key}",
            get(get_typed_setting).post(update_typed_setting),
        )
        .route(
            "/Users/{user_id}/Policy",
            get(get_user_policy_not_found).post(update_user_policy),
        )
        .route(
            "/Users/{user_id}/Configuration",
            get(get_user_configuration_not_found).post(update_user_configuration),
        )
        .route(
            "/Users/{user_id}/Configuration/Partial",
            post(update_user_configuration_partial),
        )
        // 用户头像
        .route(
            "/Users/{user_id}/Images/{image_type}",
            get(get_user_image)
                .head(get_user_image)
                .post(upload_user_image)
                .delete(delete_user_image),
        )
        .route(
            "/Users/{user_id}/Images/{image_type}/Delete",
            post(delete_user_image),
        )
        .route(
            "/Users/{user_id}/Images/{image_type}/{index}",
            get(get_user_image_by_index)
                .head(get_user_image_by_index)
                .post(upload_user_image_by_index)
                .delete(delete_user_image_by_index),
        )
        .route(
            "/Users/{user_id}/Images/{image_type}/{index}/Delete",
            post(delete_user_image_by_index),
        )
        .route("/Sessions/Logout", post(logout))
}
