//! Administrator HTTP endpoints for importing an Emby server.

use axum::{
    Json, Router,
    extract::{Extension, Path, State},
    http::StatusCode,
    routing::{delete, post},
};
use emby_app::emby_migration;
use emby_core::error::{AppError, AppResult};
use emby_dto::admin::{
    EmbyImportAccepted, EmbyImportJob, EmbyMigrationPreview, EmbyMigrationPreviewRequest,
    EmbyMigrationRequest,
};
use uuid::Uuid;

use crate::{middleware::auth::AuthenticatedUser, state::ApiState};

#[cfg(test)]
mod tests;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Import/Emby/Preview", post(preview))
        .route("/Linlang/Import/Emby", post(import).get(list_jobs))
        .route("/Linlang/Import/Emby/{id}", delete(delete_job))
        .route("/Linlang/Import/Emby/{id}/Cancel", post(cancel_job))
}

fn require_admin(auth: &AuthenticatedUser) -> AppResult<()> {
    if auth.is_admin {
        Ok(())
    } else {
        Err(AppError::Forbidden("Admin access required".into()))
    }
}

async fn preview(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<EmbyMigrationPreviewRequest>,
) -> AppResult<Json<EmbyMigrationPreview>> {
    require_admin(&auth)?;
    emby_migration::preview_source(&state.inner, &state.playback_reporting, request)
        .await
        .map(Json)
}

async fn import(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<EmbyMigrationRequest>,
) -> AppResult<(StatusCode, Json<EmbyImportAccepted>)> {
    require_admin(&auth)?;
    let accepted = emby_migration::start_import_job(&state.inner, request, || {
        state.try_begin_emby_migration()
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

async fn cancel_job(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(job_id): Path<Uuid>,
) -> AppResult<(StatusCode, Json<EmbyImportAccepted>)> {
    require_admin(&auth)?;
    let accepted = emby_migration::cancel_import_job(&state.inner, job_id).await?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

async fn list_jobs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<Vec<EmbyImportJob>>> {
    require_admin(&auth)?;
    emby_migration::list_import_jobs(&state.inner)
        .await
        .map(Json)
}

async fn delete_job(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(job_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    require_admin(&auth)?;
    emby_migration::delete_import_job(&state.inner, job_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
