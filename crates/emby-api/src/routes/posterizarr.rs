use axum::{
    Json, Router,
    extract::{Extension, State},
    routing::{get, post},
};
use emby_core::error::AppResult;
use emby_dto::admin::{
    PosterizarrConfigView, PosterizarrLogEntry, PosterizarrTestRequest, PosterizarrTestResult,
    UpdatePosterizarrConfigPayload,
};

use crate::{middleware::auth::AuthenticatedUser, routes::access::require_admin, state::ApiState};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Linlang/Posterizarr/Config",
            get(get_config).post(update_config),
        )
        .route("/Linlang/Posterizarr/Test", post(test_connection))
        .route("/Linlang/Posterizarr/Logs", get(logs))
}

async fn ensure_loaded(state: &ApiState) -> AppResult<()> {
    if state.posterizarr.load_failure() {
        state.posterizarr.load(state).await?;
    }
    Ok(())
}

async fn get_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<PosterizarrConfigView>> {
    require_admin(&auth)?;
    let _lock = state.posterizarr_config_update_lock.lock().await;
    ensure_loaded(&state).await?;
    Ok(Json(state.posterizarr.config_view()))
}

async fn update_config(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(patch): Json<UpdatePosterizarrConfigPayload>,
) -> AppResult<Json<PosterizarrConfigView>> {
    require_admin(&auth)?;
    let _lock = state.posterizarr_config_update_lock.lock().await;
    ensure_loaded(&state).await?;
    state.posterizarr.save(&state, patch).await?;
    Ok(Json(state.posterizarr.config_view()))
}

async fn test_connection(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Json(request): Json<PosterizarrTestRequest>,
) -> AppResult<Json<PosterizarrTestResult>> {
    require_admin(&auth)?;
    {
        let _lock = state.posterizarr_config_update_lock.lock().await;
        ensure_loaded(&state).await?;
    }
    Ok(Json(state.posterizarr.test_connection(&request).await?))
}

async fn logs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<Json<Vec<PosterizarrLogEntry>>> {
    require_admin(&auth)?;
    let _lock = state.posterizarr_config_update_lock.lock().await;
    ensure_loaded(&state).await?;
    Ok(Json(state.posterizarr.logs()))
}
