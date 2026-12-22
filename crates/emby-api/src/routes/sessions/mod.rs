//! SessionsService + PlaystateService route handlers.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
};
use emby_core::{
    error::{AppError, AppResult},
    state::{PlaybackProgressUpdate, WsMessage},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use uuid::Uuid;

use crate::middleware::auth::AuthenticatedUser;
use crate::middleware::public_ids::{
    resolve_media_item_id_cached, resolve_media_resource_id_cached,
};
use crate::routes::access::require_item_access;
use crate::routes::activity;
use crate::routes::items::row_to_dto_with_server_id;
use crate::routes::library::emby_date;
use crate::state::ApiState;
use emby_dto::session::{PlaybackProgressInfo, QueueItem};

pub(crate) const EMBY_COMPAT_VERSION: &str = "4.9.5.0";
pub(super) const SESSION_STATE_KEY: &str = "LinlangSessionState";
pub(super) const PLAY_QUEUE_STATE_KEY: &str = "PlayQueue";
pub(super) const ADDITIONAL_USERS_STATE_KEY: &str = "AdditionalUsers";
pub(super) const PLAYER_STATE_KEY: &str = "PlayerState";
pub(super) const CURRENT_PLAYLIST_ITEM_ID_KEY: &str = "CurrentPlaylistItemId";

mod api_keys;
mod control;
mod playstate;
mod runtime;

#[cfg(test)]
mod tests;

use api_keys::*;
use control::*;
use playstate::*;
use runtime::*;

pub(crate) use playstate::build_user_item_data_json;
pub(crate) use runtime::{session_player_state, subscribe_sessions};

pub fn router() -> Router<ApiState> {
    Router::new()
        // Sessions — 符合 openapi.json
        .route("/Sessions", get(get_sessions))
        .route("/Sessions/Capabilities", post(update_capabilities))
        .route(
            "/Sessions/Capabilities/Full",
            post(update_full_capabilities),
        )
        .route("/Sessions/PlayQueue", get(get_play_queue))
        .route("/Sessions/{id}/Command", post(send_command))
        .route("/Sessions/{id}/Command/{command}", post(send_named_command))
        .route("/Sessions/{id}/Playing", post(instruct_play))
        .route("/Sessions/{id}/Playing/{command}", post(playstate_command))
        .route("/Sessions/{id}/Message", post(send_message))
        .route("/Sessions/{id}/Viewing", post(instruct_viewing))
        .route("/Sessions/{id}/System/{command}", post(send_system_command))
        .route(
            "/Sessions/{id}/Users/{user_id}",
            post(add_session_user).delete(remove_session_user),
        )
        .route(
            "/Sessions/{id}/Users/{user_id}/Delete",
            post(remove_session_user),
        )
        // Auth/Keys
        .route("/Auth/Keys", get(list_api_keys).post(create_api_key))
        .route("/Auth/Keys/{key}", delete(delete_api_key))
        .route("/Auth/Keys/{key}/Delete", post(delete_api_key_post))
        .route("/Auth/Providers", get(list_auth_providers))
        // PlaystateService
        .route("/Sessions/Playing", post(report_playback_started))
        .route("/Sessions/Playing/Progress", post(report_playback_progress))
        .route("/Sessions/Playing/Ping", post(ping_playback))
        .route("/Sessions/Playing/Stopped", post(report_playback_stopped))
        .route(
            "/Users/{user_id}/PlayedItems/{id}",
            post(mark_played).delete(mark_unplayed),
        )
        .route(
            "/Users/{user_id}/PlayedItems/{id}/Delete",
            post(mark_unplayed),
        )
        .route(
            "/Users/{user_id}/PlayingItems/{id}",
            post(report_user_playing).delete(report_user_stopped),
        )
        .route(
            "/Users/{user_id}/PlayingItems/{id}/Delete",
            post(report_user_stopped),
        )
        .route(
            "/Users/{user_id}/PlayingItems/{id}/Progress",
            post(report_user_progress),
        )
        .route(
            "/Users/{user_id}/Items/{id}/UserData",
            post(update_user_data),
        )
}

pub(super) fn stable_numeric_id(value: &str) -> i64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    (h.finish() & 0x7fff_ffff) as i64
}

pub(super) fn canonical_session_id(value: &str) -> String {
    Uuid::parse_str(value)
        .map(|id| id.simple().to_string())
        .unwrap_or_else(|_| value.to_string())
}

pub(super) async fn parse_session_media_id(state: &ApiState, id: &str) -> AppResult<Uuid> {
    resolve_media_item_id_cached(&state.inner, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) async fn resolve_playback_report_item_id(
    state: &ApiState,
    id: &str,
) -> AppResult<Option<Uuid>> {
    resolve_media_resource_id_cached(&state.inner, id).await
}
