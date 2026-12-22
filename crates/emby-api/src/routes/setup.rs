//! First-run administrator setup for Linlang's bundled Web UI.
//!
//! This is intentionally a Linlang-specific surface. It is public only while
//! the database has no users, then becomes permanently unavailable.

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::error::{AppError, AppResult};
use emby_db::repo::users::InitialAdminCreateResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::{
    routes::{
        activity,
        users::{default_user_configuration, default_user_policy, password_hash_for},
    },
    state::ApiState,
};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Setup/Status", get(get_setup_status))
        .route("/Setup/InitialAdmin", post(create_initial_administrator))
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SetupStatus {
    needs_initial_admin: bool,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct InitialAdminBody {
    username: Option<String>,
    password: Option<String>,
}

async fn get_setup_status(State(state): State<ApiState>) -> AppResult<impl IntoResponse> {
    Ok(Json(SetupStatus {
        needs_initial_admin: !emby_db::repo::users::exists_any(&state.db).await?,
    }))
}

async fn create_initial_administrator(
    State(state): State<ApiState>,
    Json(body): Json<InitialAdminBody>,
) -> AppResult<impl IntoResponse> {
    let username = body
        .username
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::ValidationError("Username is required".into()))?;
    let password = body
        .password
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::ValidationError("Password is required".into()))?;
    if password.chars().count() < 8 {
        return Err(AppError::ValidationError(
            "Password must contain at least 8 characters".into(),
        ));
    }

    let password_hash = password_hash_for(password)?;
    let policy = default_user_policy();
    let mut policy = policy.as_object().cloned().unwrap_or_default();
    policy.insert("IsAdministrator".into(), Value::Bool(true));
    let policy = Value::Object(policy);
    let configuration = default_user_configuration();

    let user_id = match emby_db::repo::users::create_initial_admin(
        &state.db,
        username,
        &password_hash,
        &policy,
        &configuration,
    )
    .await?
    {
        InitialAdminCreateResult::Created(id) => id,
        InitialAdminCreateResult::AlreadyInitialized => {
            return Err(AppError::PlainText {
                status: StatusCode::CONFLICT,
                message: "Initial setup has already been completed.".into(),
            });
        }
        InitialAdminCreateResult::DuplicateUsername => {
            return Err(AppError::ValidationError(format!(
                "User '{username}' already exists"
            )));
        }
    };

    if let Err(error) = activity::record_user_created(&state, user_id, username).await {
        warn!(%error, "Initial administrator was created, but the activity event could not be recorded");
    }
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::User {
            kind: emby_core::webhook::UserWebhookKind::Created,
            user_id: Some(user_id),
            user_name: username.to_string(),
            device_name: None,
            client_name: None,
            device_id: None,
            remote_end_point: None,
        });
    info!(username, "Created initial Linlang administrator");
    Ok(StatusCode::NO_CONTENT)
}
