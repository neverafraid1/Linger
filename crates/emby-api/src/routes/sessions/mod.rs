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
use crate::resource_ids::{parse_media_id, resolve_media_item_id_cached};
use crate::routes::access::require_item_access;
use crate::routes::activity;
use crate::routes::devices::admin_page_window;
use crate::routes::ensure_json_object;
use crate::routes::items::row_to_dto_with_server_id;
use crate::routes::library::emby_date;
use crate::state::{ApiState, PlaybackReportKind};
use emby_dto::session::{PlaybackProgressInfo, QueueItem};

pub(crate) use emby_app::types::EMBY_COMPAT_VERSION;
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
pub(crate) use runtime::{load_now_playing_items, session_player_state, subscribe_sessions};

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
        .route("/Sessions/{id}/System/{command}", post(send_named_command))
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
        .route("/Auth/Keys/{key}/Delete", post(delete_api_key))
        .route("/Auth/Providers", get(list_auth_providers))
        // PlaystateService
        .route(
            "/Sessions/Playing",
            playback_report(PlaybackReportKind::Start),
        )
        .route(
            "/Sessions/Playing/Progress",
            playback_report(PlaybackReportKind::Progress),
        )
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
            legacy_playback_report(PlaybackReportKind::Start).delete(report_user_stopped),
        )
        .route(
            "/Users/{user_id}/PlayingItems/{id}/Delete",
            post(report_user_stopped),
        )
        .route(
            "/Users/{user_id}/PlayingItems/{id}/Progress",
            legacy_playback_report(PlaybackReportKind::Progress),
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

pub(super) async fn parse_session_media_id(state: &ApiState, id: &str) -> AppResult<i64> {
    resolve_media_item_id_cached(&state.inner, id)
        .await?
        .ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))
}

pub(super) fn resolve_playback_report_item_id(id: &str) -> Option<i64> {
    parse_media_id(id)
}
