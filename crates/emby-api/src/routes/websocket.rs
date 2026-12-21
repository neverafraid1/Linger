//! WebSocket 端点 — 兼容 Emby/Jellyfin 客户端的 WebSocket 协议。
//!
//! Emby 客户端（Infuse、Emby Theater 等）通过 WebSocket 接收：
//! - KeepAlive ping/pong
//! - 播放状态推送（SessionsUpdated）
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
use serde_json::{Value, json};
use std::time::Duration;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::state::ApiState;
use crate::{middleware::auth::AuthenticatedUser, routes::sessions::can_access_session};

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
    #[serde(alias = "api_key", alias = "ApiKey")]
    api_key: Option<String>,
    #[serde(alias = "DeviceId", alias = "deviceid")]
    device_id: Option<String>,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<WsQuery>,
) -> impl IntoResponse {
    let api_key = q.api_key.unwrap_or_default();
    let device_id = q.device_id.unwrap_or_else(|| auth.device_id.clone());

    ws.on_upgrade(move |socket| handle_socket(socket, state, auth, api_key, device_id))
}

/// Atomically unregisters this WebSocket connection only if it is still the
/// active channel for `session_id`, even when the connection task is aborted.
struct WsConnectionGuard {
    state: ApiState,
    session_id: String,
    tx: tokio::sync::broadcast::Sender<String>,
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        self.state
            .ws_connections
            .remove_if(&self.session_id, |_, connection| {
                connection.same_channel(&self.tx)
            });
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    state: ApiState,
    auth: AuthenticatedUser,
    _api_key: String,
    device_id: String,
) {
    info!("WebSocket connected: device={device_id}");

    // 订阅全局广播
    let mut broadcast_rx = state.ws_broadcast_tx.subscribe();
    // Session telemetry is only useful to server administrators. Keeping it
    // off ordinary playback sockets prevents a progress update from fanning
    // out to every concurrent viewer.
    let mut admin_broadcast_rx = state.ws_admin_broadcast_tx.subscribe();
    // Remote-control commands are addressed to one active session, never
    // broadcast to every connected client.
    let session_id = auth.session_id.clone();
    let (session_tx, mut session_rx) = tokio::sync::broadcast::channel(64);
    state
        .ws_connections
        .insert(session_id.clone(), session_tx.clone());
    let _connection_guard = WsConnectionGuard {
        state: state.clone(),
        session_id,
        tx: session_tx,
    };

    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.tick().await; // 跳过第一次立即触发

    loop {
        tokio::select! {
            // 客户端消息
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        handle_client_message(&mut socket, &auth, &text).await;
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let _ = socket.send(Message::Pong(data)).await;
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
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket global broadcast receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            message = admin_broadcast_rx.recv(), if auth.is_admin => {
                match message {
                    Ok(msg) => {
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket administrator broadcast receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            message = session_rx.recv() => {
                match message {
                    Ok(msg) => {
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket session receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            // 定期 KeepAlive
            _ = ping_interval.tick() => {
                let msg = json!({
                    "MessageType": "KeepAlive",
                    "MessageId": Uuid::new_v4().simple().to_string(),
                });
                if let Ok(text) = serde_json::to_string(&msg) {
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                // Session telemetry is an administrator-only view. Ordinary
                // playback clients already report their own state through the
                // HTTP heartbeat, so scanning every active session for each
                // socket adds O(connections × sessions) work with no client
                // visible benefit.
                if auth.is_admin {
                    send_sessions_update(&mut socket, &state, &auth).await;
                }
            }
        }
    }
}

/// 处理客户端发来的消息
async fn handle_client_message(socket: &mut WebSocket, auth: &AuthenticatedUser, text: &str) {
    #[derive(Deserialize)]
    struct ClientMsg {
        #[serde(rename = "MessageType")]
        message_type: Option<String>,
    }

    let msg: ClientMsg = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(_) => return,
    };

    match msg.message_type.as_deref() {
        Some("KeepAlive") => {
            // 回复 KeepAlive
            let reply = json!({
                "MessageType": "KeepAlive",
                "MessageId": Uuid::new_v4().simple().to_string(),
            });
            if let Ok(t) = serde_json::to_string(&reply) {
                let _ = socket.send(Message::Text(t.into())).await;
            }
        }
        Some("SessionsStart") => {
            // 客户端请求开始接收 sessions 更新
            debug!("Client requested SessionsStart");
        }
        Some("SessionsStop") => {
            debug!("Client requested SessionsStop");
        }
        Some("ScheduledTasksInfoStart") if auth.is_admin => {
            debug!("Client requested ScheduledTasksInfoStart");
        }
        Some("ScheduledTasksInfoStop") => {}
        Some(other) => {
            debug!("Unknown WS message type: {other}");
        }
        None => {}
    }
}

/// 推送当前 sessions 列表
async fn send_sessions_update(socket: &mut WebSocket, state: &ApiState, auth: &AuthenticatedUser) {
    let sessions = match state.active_sessions_snapshot().await {
        Ok(s) => s,
        Err(error) => {
            warn!("Failed to load sessions for WebSocket update: {error}");
            return;
        }
    };

    let sessions_json: Vec<Value> = sessions
        .iter()
        .filter(|session| can_access_session(auth, session))
        .map(|s| {
            json!({
                "Id": s.id,
                "UserId": s.user_id,
                "DeviceId": s.device_id,
                "DeviceName": s.device_name,
                "Client": s.client_name,
                "ApplicationVersion": s.app_version,
                "LastActivityDate": s.last_activity_date,
                "IsActive": s.is_active,
            })
        })
        .collect();

    let msg = json!({
        "MessageType": "Sessions",
        "Data": sessions_json,
        "MessageId": Uuid::new_v4().simple().to_string(),
    });

    if let Ok(text) = serde_json::to_string(&msg) {
        let _ = socket.send(Message::Text(text.into())).await;
    }
}
