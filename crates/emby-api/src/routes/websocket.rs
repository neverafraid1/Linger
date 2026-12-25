//! WebSocket 端点 — 兼容 Emby/Jellyfin 客户端的 WebSocket 协议。
//!
//! Emby 客户端（Infuse、Emby Theater 等）通过 WebSocket 接收：
//! - KeepAlive ping/pong
//! - 管理员订阅的播放状态推送（Sessions）
//! - 媒体库更新通知（LibraryChanged）
//! - 计划任务进度（ScheduledTasksInfo）
//!
//! 连接 URL: /socket?api_key=TOKEN&deviceId=xxx
//! 或通过 Header: X-Emby-Authorization

use axum::{
    Router,
    extract::{
        Extension, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
    routing::get,
};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::state::{ApiState, WsConnectionGuard};
use crate::{
    middleware::auth::{
        AuthenticatedUser, device_is_disabled, user_is_disabled, user_policy_allows_device,
    },
    routes::sessions::subscribe_sessions,
};
use tokio::sync::broadcast;

const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

pub fn router() -> Router<ApiState> {
    Router::new()
        // Emby 客户端使用 /socket 或 /embywebsocket
        .route("/socket", get(ws_handler))
        .route("/embywebsocket", get(ws_handler))
        // Jellyfin 客户端使用 /socket 或 /hub
        .route("/hub", get(ws_handler))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct WsQuery {
    #[serde(alias = "DeviceId", alias = "deviceid")]
    device_id: Option<String>,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<WsQuery>,
) -> impl IntoResponse {
    let device_id = q
        .device_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| auth.device_id.clone());

    ws.on_upgrade(move |socket| handle_socket(socket, state, auth, device_id))
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: decompose into emby-app"
)]
async fn handle_socket(
    mut socket: WebSocket,
    state: ApiState,
    auth: AuthenticatedUser,
    device_id: String,
) {
    info!("WebSocket connected: device={device_id}");

    // 订阅全局广播
    let mut broadcast_rx = state.ws_broadcast_tx.subscribe();
    let mut admin_broadcast_rx = auth
        .is_admin
        .then(|| state.ws_admin_broadcast_tx.subscribe());
    let mut sessions_rx = None;
    // Remote-control commands are addressed to one active session, never
    // broadcast to every connected client. API-key connections with distinct
    // `?deviceId=` values get isolated slots so concurrent devices neither
    // evict each other nor miss `DELETE /Devices?Id=` eviction.
    let session_id = if auth.is_api_key && device_id != auth.device_id {
        format!("{}:{device_id}", auth.session_id)
    } else {
        auth.session_id.clone()
    };
    let (connection_id, mut session_rx) = state.register_ws_connection(
        session_id.clone(),
        auth.user_id,
        device_id.clone(),
        &auth.token,
    );
    let _connection_guard = WsConnectionGuard::new(state.clone(), session_id, connection_id);

    // Re-verify token and device active status after registration so revocations
    // that raced the HTTP 101 WebSocket upgrade window terminate immediately.
    if !is_ws_auth_still_active(&state, &auth, &device_id).await {
        info!("WebSocket token revoked during upgrade window: device={device_id}");
        send_ws_close(&mut socket).await;
        return;
    }

    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.tick().await; // 跳过第一次立即触发

    loop {
        tokio::select! {
            // 客户端消息
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        if !handle_client_message(&mut socket, &state, &auth, &mut sessions_rx, &text).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !send_ws_message(&mut socket, Message::Pong(data)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        info!("WebSocket disconnected: device={device_id}");
                        break;
                    }
                    Some(Err(e)) => {
                        warn!("WebSocket error for device={device_id}: {e}");
                        break;
                    }
                    Some(Ok(_)) => {} // Binary, Pong 等忽略
                }
            }

            // 广播消息（来自服务器端推送）
            message = broadcast_rx.recv() => {
                match message {
                    Ok(msg) => {
                        if !send_ws_message(&mut socket, Message::Text(msg.into())).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket global broadcast receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            message = recv_optional(&mut admin_broadcast_rx) => {
                match message {
                    Ok(msg) => {
                        if !send_ws_message(&mut socket, Message::Text(msg.into())).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket administrator broadcast receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            message = recv_optional(&mut sessions_rx) => {
                match message {
                    Ok(msg) => {
                        if !send_ws_message(&mut socket, Message::Text(msg.into())).await {
                            break;
                        }
                    }
                    // Each message replaces the entire list. Read the latest next.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => sessions_rx = None,
                }
            }

            message = session_rx.recv() => {
                match message {
                    Ok(msg) => {
                        if !send_ws_message(&mut socket, Message::Text(msg.into())).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket session receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        send_ws_close(&mut socket).await;
                        break;
                    }
                }
            }

            // 定期 KeepAlive + WebSocket Ping 探测半开连接
            _ = ping_interval.tick() => {
                let msg = json!({
                    "MessageType": "KeepAlive",
                    "MessageId": Uuid::new_v4().simple().to_string(),
                });
                if let Ok(text) = serde_json::to_string(&msg)
                    && !send_ws_message(&mut socket, Message::Text(text.into())).await
                {
                    break;
                }
                if !send_ws_message(&mut socket, Message::Ping(axum::body::Bytes::new())).await {
                    break;
                }
            }
        }
    }
}

async fn send_ws_message(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

async fn send_ws_close(socket: &mut WebSocket) {
    let _ = tokio::time::timeout(WS_CLOSE_SEND_TIMEOUT, socket.send(Message::Close(None))).await;
}

async fn is_ws_auth_still_active(
    state: &ApiState,
    auth: &AuthenticatedUser,
    device_id: &str,
) -> bool {
    if auth.token.is_empty() {
        return false;
    }
    if device_is_disabled(&state.inner, device_id)
        .await
        .unwrap_or(true)
    {
        return false;
    }
    if device_id != auth.device_id
        && device_is_disabled(&state.inner, &auth.device_id)
            .await
            .unwrap_or(true)
    {
        return false;
    }
    if state
        .cached_session(&auth.token)
        .await
        .is_some_and(|cached| cached.device_id == device_id)
        || state
            .cached_api_key_session(&auth.token, device_id)
            .await
            .is_some()
    {
        return true;
    }
    if auth.is_api_key {
        let Ok(Some(_)) = emby_db::repo::api_keys::get_by_key(&state.db, &auth.token).await else {
            return false;
        };
        if auth.user_id.is_nil() {
            return true;
        }
        return match emby_db::repo::users::get_by_id(&state.db, auth.user_id).await {
            Ok(Some(user)) => {
                !user_is_disabled(&user) && user_policy_allows_device(&user.policy, device_id)
            }
            _ => false,
        };
    }
    let Ok(Some(session)) = emby_db::repo::sessions::get_by_token(&state.db, &auth.token).await
    else {
        return false;
    };
    if !session.is_active {
        return false;
    }
    match session.user_id {
        Some(user_id) => match emby_db::repo::users::get_by_id(&state.db, user_id).await {
            Ok(Some(user)) => {
                !user_is_disabled(&user)
                    && user_policy_allows_device(&user.policy, &session.device_id)
                    && user_policy_allows_device(&user.policy, device_id)
            }
            _ => false,
        },
        None => true,
    }
}

/// 处理客户端发来的消息；发送超时或断开时返回 `false` 以便主循环及时退出。
async fn handle_client_message(
    socket: &mut WebSocket,
    state: &ApiState,
    auth: &AuthenticatedUser,
    sessions_rx: &mut Option<broadcast::Receiver<String>>,
    text: &str,
) -> bool {
    #[derive(Deserialize)]
    struct ClientMsg {
        #[serde(rename = "MessageType")]
        message_type: Option<String>,
    }

    let msg: ClientMsg = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(_) => return true,
    };

    match msg.message_type.as_deref() {
        Some("KeepAlive") => {
            // 回复 KeepAlive
            let reply = json!({
                "MessageType": "KeepAlive",
                "MessageId": Uuid::new_v4().simple().to_string(),
            });
            if let Ok(t) = serde_json::to_string(&reply) {
                return send_ws_message(socket, Message::Text(t.into())).await;
            }
            true
        }
        Some("SessionsStart") if auth.is_admin => {
            sessions_rx.get_or_insert_with(|| subscribe_sessions(state));
            true
        }
        Some("SessionsStop") => {
            *sessions_rx = None;
            true
        }
        Some("ScheduledTasksInfoStart") if auth.is_admin => {
            debug!("Client requested ScheduledTasksInfoStart");
            true
        }
        Some("ScheduledTasksInfoStop") => true,
        Some(other) => {
            debug!("Unknown WS message type: {other}");
            true
        }
        None => true,
    }
}

async fn recv_optional(
    receiver: &mut Option<broadcast::Receiver<String>>,
) -> Result<String, broadcast::error::RecvError> {
    match receiver {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emby_core::{
        config::AppConfig,
        state::{AppState, SessionCache},
    };
    use emby_media::transcode::TranscodeManager;
    use std::sync::Arc;

    #[tokio::test]
    async fn post_upgrade_auth_reverification_detects_cached_eviction_and_disabled_devices() {
        let config = AppConfig {
            database_url: "postgres://localhost/unused".into(),
            database_max_connections: 1,
            redis_url: None,
            redis_key_prefix: "test".into(),
            server_host: "127.0.0.1".into(),
            server_port: 0,
            ffmpeg_path: "ffmpeg".into(),
            ffprobe_path: "ffprobe".into(),
            transcode_dir: std::env::temp_dir(),
            cache_dir: std::env::temp_dir(),
            config_dir: std::env::temp_dir(),
            data_dir: std::env::temp_dir(),
            server_id: "ws-auth-reverify".into(),
            web_dir: None,
        };
        let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
        pool.close().await;
        let tm = Arc::new(TranscodeManager::new("ffmpeg", std::env::temp_dir()));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (app, _, _) = AppState::new(pool, config, tx, None);
        let state = ApiState::new(app, tm);

        let user_id = Uuid::new_v4();
        let auth = AuthenticatedUser {
            user_id,
            user_name: Some("alice".into()),
            is_admin: false,
            is_api_key: false,
            device_id: "tv-1".into(),
            client_name: Some("Emby".into()),
            token: "live-token".into(),
            session_id: "sess-1".into(),
        };

        state.cache_device_disabled("tv-1".into(), false).await;
        state
            .cache_session(
                "live-token".into(),
                SessionCache {
                    session_id: "sess-1".into(),
                    user_id,
                    user_name: Some("alice".into()),
                    device_id: "tv-1".into(),
                    is_admin: false,
                    is_api_key: false,
                    client_name: Some("Emby".into()),
                    device_name: Some("TV".into()),
                },
            )
            .await;
        assert!(is_ws_auth_still_active(&state, &auth, "tv-1").await);
        // Mismatched query `?deviceId=` must NOT short-circuit on `cached_session`
        // (must verify against DB user device policy instead).
        state.cache_device_disabled("other-tv".into(), false).await;
        assert!(!is_ws_auth_still_active(&state, &auth, "other-tv").await);

        // Multi-device API key cached per-(token, device_id) short-circuits cleanly.
        let api_auth = AuthenticatedUser {
            is_api_key: true,
            token: "api-key-1".into(),
            ..auth.clone()
        };
        state
            .cache_api_key_session(
                "api-key-1".into(),
                "script-dev-2".into(),
                SessionCache {
                    session_id: "sess-api-2".into(),
                    user_id,
                    user_name: Some("alice".into()),
                    device_id: "script-dev-2".into(),
                    is_admin: true,
                    is_api_key: true,
                    client_name: Some("Script".into()),
                    device_name: Some("Worker".into()),
                },
            )
            .await;
        state
            .cache_device_disabled("script-dev-2".into(), false)
            .await;
        assert!(is_ws_auth_still_active(&state, &api_auth, "script-dev-2").await);
        assert!(!is_ws_auth_still_active(&state, &api_auth, "other-tv").await);

        // Device disabled during upgrade window -> rejected immediately.
        state.cache_device_disabled("tv-1".into(), true).await;
        assert!(!is_ws_auth_still_active(&state, &auth, "tv-1").await);
        state.cache_device_disabled("tv-1".into(), false).await;

        // Session revoked during upgrade window -> cache evicted & DB check rejects.
        state.remove_cached_session("live-token").await;
        assert!(!is_ws_auth_still_active(&state, &auth, "tv-1").await);
    }
}
