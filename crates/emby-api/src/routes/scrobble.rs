//! REST endpoints for Trakt & DuckLog personal OAuth binding, sync options,
//! manual Pull/Push sync, and operation logs (`/Linlang/Scrobble/{provider}/*`).
//!
//! Security & auth invariants:
//! - Always operates strictly on the currently logged-in user (`auth.user_id`).
//! - Rejects API-key auth and `Uuid::nil()` (requires an interactive user login).
//! - Never leaks upstream OAuth tokens, client_ids, or upstream HTTP 401 codes.

use axum::{
    Json, Router,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::MediaResourceKind,
};
use emby_db::repo::scrobble::ScrobbleAccountOptionsUpdate;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{parse_media_id, resolve_media_resource_kind_cached};
use crate::routes::access::UserAccessContext;
use crate::scrobble::{ScrobbleProvider, export_user, import_user};
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/Linlang/Scrobble/{provider}/Status", get(get_status))
        .route(
            "/Linlang/Scrobble/{provider}/DeviceCode",
            post(start_device_code),
        )
        .route(
            "/Linlang/Scrobble/{provider}/DevicePoll",
            post(poll_device_code),
        )
        .route(
            "/Linlang/Scrobble/{provider}/Disconnect",
            post(disconnect_account),
        )
        .route("/Linlang/Scrobble/{provider}/Options", post(update_options))
        .route(
            "/Linlang/Scrobble/{provider}/Sync/Import",
            post(trigger_import),
        )
        .route(
            "/Linlang/Scrobble/{provider}/Sync/Export",
            post(trigger_export),
        )
        .route(
            "/Linlang/Scrobble/{provider}/Logs",
            get(get_logs).delete(clear_logs),
        )
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct ImportQuery {
    #[serde(alias = "forceFull", alias = "force_full")]
    force_full: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct AvailableLibraryDto {
    id: String,
    name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ScrobbleStatusDto {
    provider: String,
    display_name: String,
    configured: bool,
    connected: bool,
    enabled: bool,
    remote_username: Option<String>,
    supports_collection: bool,
    scrobble_enabled: bool,
    sync_manual_playstate: bool,
    sync_favorites: bool,
    sync_collection: bool,
    import_watched_enabled: bool,
    import_playback_progress: bool,
    skip_unwatched_import: bool,
    excluded_library_ids: Vec<String>,
    available_libraries: Vec<AvailableLibraryDto>,
    last_sync_at: Option<chrono::DateTime<chrono::Utc>>,
    last_error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateOptionsBody {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    scrobble_enabled: bool,
    #[serde(default = "default_true")]
    sync_manual_playstate: bool,
    #[serde(default)]
    sync_favorites: bool,
    #[serde(default)]
    sync_collection: bool,
    #[serde(default = "default_true")]
    import_watched_enabled: bool,
    #[serde(default = "default_true")]
    import_playback_progress: bool,
    #[serde(default = "default_true")]
    skip_unwatched_import: bool,
    #[serde(
        default,
        deserialize_with = "crate::resource_ids::deserialize_media_id_vec"
    )]
    excluded_library_ids: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn parse_provider(raw: &str) -> AppResult<ScrobbleProvider> {
    ScrobbleProvider::parse(raw)
        .ok_or_else(|| AppError::NotFound(format!("Unknown scrobble provider '{raw}'")))
}

/// Requires an interactive logged-in user session (rejects API keys and nil user).
fn require_interactive_user(auth: &AuthenticatedUser) -> AppResult<Uuid> {
    if auth.is_api_key || auth.user_id.is_nil() {
        return Err(AppError::Forbidden(
            "Scrobble integration requires an interactive user login".into(),
        ));
    }
    Ok(auth.user_id)
}

async fn get_status(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let access = UserAccessContext::load(&state, user_id).await?;
    let visible_set: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    let all_libraries = emby_db::repo::libraries::get_all(&state.db).await?;
    let mut available_libraries = Vec::new();
    for lib in all_libraries {
        if visible_set.contains(&lib.id) {
            available_libraries.push(AvailableLibraryDto {
                id: lib.id.to_string(),
                name: lib.name,
            });
        }
    }

    let configured = state.scrobble.client.is_configured(provider);
    let account = emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str()).await?;
    let dto = match account {
        Some(acc) => {
            let excluded_ids: Vec<String> = acc
                .excluded_library_ids
                .iter()
                .filter(|id| visible_set.contains(id))
                .map(ToString::to_string)
                .collect();
            ScrobbleStatusDto {
                provider: provider.as_str().into(),
                display_name: provider.display_name().into(),
                configured,
                connected: true,
                enabled: acc.enabled,
                remote_username: acc.remote_username,
                supports_collection: provider.supports_collection(),
                scrobble_enabled: acc.scrobble_enabled,
                sync_manual_playstate: acc.sync_manual_playstate,
                sync_favorites: acc.sync_favorites,
                sync_collection: provider.supports_collection() && acc.sync_collection,
                import_watched_enabled: acc.import_watched_enabled,
                import_playback_progress: acc.import_playback_progress,
                skip_unwatched_import: acc.skip_unwatched_import,
                excluded_library_ids: excluded_ids,
                available_libraries,
                last_sync_at: acc.last_sync_at,
                last_error: acc.last_error,
            }
        }
        None => ScrobbleStatusDto {
            provider: provider.as_str().into(),
            display_name: provider.display_name().into(),
            configured,
            connected: false,
            enabled: false,
            remote_username: None,
            supports_collection: provider.supports_collection(),
            scrobble_enabled: true,
            sync_manual_playstate: true,
            sync_favorites: false,
            sync_collection: false,
            import_watched_enabled: true,
            import_playback_progress: true,
            skip_unwatched_import: true,
            excluded_library_ids: Vec::new(),
            available_libraries,
            last_sync_at: None,
            last_error: None,
        },
    };
    Ok(Json(dto))
}

async fn start_device_code(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let dto = state
        .scrobble
        .client
        .start_device_flow(&state.inner, user_id, provider)
        .await
        .map_err(|err| err.into_api_error())?;
    Ok(Json(dto))
}

async fn poll_device_code(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let result = state
        .scrobble
        .client
        .poll_device_flow(&state.inner, user_id, provider)
        .await
        .map_err(|err| err.into_api_error())?;
    if result.status == "authorized" {
        if let Err(err) = state.scrobble.reload(&state.inner).await {
            tracing::warn!(%err, "Failed to reload scrobble cache after authorization");
        }
        let detail = match result.remote_username.as_deref() {
            Some(name) => format!("已连接账号 {name}"),
            None => "账号授权成功".into(),
        };
        state
            .scrobble
            .push_log(user_id, provider, "oauth.connect", true, detail);
    }
    Ok(Json(result))
}

async fn disconnect_account(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let existing_token = {
        let lock = state
            .scrobble
            .client
            .account_locks
            .lock_for((user_id, provider));
        let _guard = lock.lock().await;
        let existing = emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str()).await?;
        emby_db::repo::scrobble::delete(&state.db, user_id, provider.as_str()).await?;
        state.scrobble.client.clear_pending_flow(user_id, provider);
        existing.map(|acc| acc.access_token)
    };

    if let Err(err) = state.scrobble.reload(&state.inner).await {
        tracing::warn!(%err, "Failed to reload scrobble cache after disconnect");
    }
    if let Some(token) = existing_token {
        state
            .scrobble
            .client
            .revoke_token_best_effort(&state.inner, provider, &token)
            .await;
    }
    state
        .scrobble
        .push_log(user_id, provider, "oauth.disconnect", true, "已断开连接");
    Ok(StatusCode::NO_CONTENT)
}

async fn update_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
    Json(body): Json<UpdateOptionsBody>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let existing = emby_db::repo::scrobble::get(&state.db, user_id, provider.as_str())
        .await?
        .ok_or_else(|| AppError::NotFound("Scrobble account is not connected".into()))?;

    let access = UserAccessContext::load(&state, user_id).await?;
    let visible_set: HashSet<i64> = access.visible_library_ids.iter().copied().collect();
    let mut resolved_excluded: Vec<i64> = Vec::new();
    for raw_id in &body.excluded_library_ids {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = parse_media_id(trimmed)
            .ok_or_else(|| AppError::ValidationError(format!("Unknown library ID '{trimmed}'")))?;
        let kind = resolve_media_resource_kind_cached(&state.inner, id)
            .await?
            .ok_or_else(|| AppError::ValidationError(format!("Unknown library ID '{trimmed}'")))?;
        if kind != MediaResourceKind::Library {
            return Err(AppError::ValidationError(format!(
                "Resource '{trimmed}' is not a library"
            )));
        }
        if !visible_set.contains(&id) {
            return Err(AppError::Forbidden(format!(
                "User does not have access to library '{trimmed}'"
            )));
        }
        if !resolved_excluded.contains(&id) {
            resolved_excluded.push(id);
        }
    }
    resolved_excluded.sort();

    let mut old_excluded = existing.excluded_library_ids.clone();
    old_excluded.sort();
    let reset_cursors = old_excluded != resolved_excluded
        || (!existing.import_watched_enabled && body.import_watched_enabled)
        || (!existing.import_playback_progress && body.import_playback_progress)
        || (existing.skip_unwatched_import && !body.skip_unwatched_import);

    let update = ScrobbleAccountOptionsUpdate {
        enabled: body.enabled,
        scrobble_enabled: body.scrobble_enabled,
        sync_manual_playstate: body.sync_manual_playstate,
        sync_favorites: body.sync_favorites,
        sync_collection: provider.supports_collection() && body.sync_collection,
        import_watched_enabled: body.import_watched_enabled,
        import_playback_progress: body.import_playback_progress,
        skip_unwatched_import: body.skip_unwatched_import,
        excluded_library_ids: resolved_excluded,
    };

    emby_db::repo::scrobble::update_options(
        &state.db,
        user_id,
        provider.as_str(),
        &update,
        reset_cursors,
    )
    .await?;
    state.scrobble.reload(&state.inner).await?;

    Ok(StatusCode::NO_CONTENT)
}

async fn trigger_import(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
    Query(query): Query<ImportQuery>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;
    let force_full = query.force_full.unwrap_or(false);

    let report = import_user(
        &state.inner,
        &state.scrobble,
        user_id,
        provider,
        force_full,
        None,
    )
    .await
    .map_err(|err| err.into_api_error())?;
    Ok(Json(report))
}

async fn trigger_export(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;

    let report = export_user(&state.inner, &state.scrobble, user_id, provider, None)
        .await
        .map_err(|err| err.into_api_error())?;
    Ok(Json(report))
}

async fn get_logs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;
    Ok(Json(state.scrobble.get_logs(user_id, provider)))
}

async fn clear_logs(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(provider_raw): Path<String>,
) -> AppResult<impl IntoResponse> {
    let provider = parse_provider(&provider_raw)?;
    let user_id = require_interactive_user(&auth)?;
    state.scrobble.clear_logs(user_id, provider);
    Ok(StatusCode::NO_CONTENT)
}
