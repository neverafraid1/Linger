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

use crate::state::ApiState;
use crate::{middleware::auth::AuthenticatedUser, routes::sessions::subscribe_sessions};
use tokio::sync::broadcast;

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
    let device_id = q
        .device_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| auth.device_id.clone());

    ws.on_upgrade(move |socket| handle_socket(socket, state, auth, api_key, device_id))
}

/// Atomically unregisters this WebSocket connection only if it is still the
/// active connection for `session_id`, even when the connection task is aborted.
/// Deliberately does NOT hold a `broadcast::Sender` clone so external eviction
/// from `state.ws_connections` immediately closes `session_rx`.
struct WsConnectionGuard {
    state: ApiState,
    session_id: String,
    connection_id: u64,
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        self.state
            .unregister_ws_connection(&self.session_id, self.connection_id);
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
    let _connection_guard = WsConnectionGuard {
        state: state.clone(),
        session_id,
        connection_id,
    };

    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.tick().await; // 跳过第一次立即触发

    loop {
        tokio::select! {
            // 客户端消息
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        handle_client_message(&mut socket, &state, &auth, &mut sessions_rx, &text).await;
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

            message = recv_optional(&mut admin_broadcast_rx) => {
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

            message = recv_optional(&mut sessions_rx) => {
                match message {
                    Ok(msg) => {
                        if socket.send(Message::Text(msg.into())).await.is_err() {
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
                        if socket.send(Message::Text(msg.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "WebSocket session receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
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
            }
        }
    }
}

/// 处理客户端发来的消息
async fn handle_client_message(
    socket: &mut WebSocket,
    state: &ApiState,
    auth: &AuthenticatedUser,
    sessions_rx: &mut Option<broadcast::Receiver<String>>,
    text: &str,
) {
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
        Some("SessionsStart") if auth.is_admin => {
            sessions_rx.get_or_insert_with(|| subscribe_sessions(state));
        }
        Some("SessionsStop") => *sessions_rx = None,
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

async fn recv_optional(
    receiver: &mut Option<broadcast::Receiver<String>>,
) -> Result<String, broadcast::error::RecvError> {
    match receiver {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}
