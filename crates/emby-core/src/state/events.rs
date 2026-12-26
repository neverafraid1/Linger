use super::*;

/// Latest position reported by a playback client. Progress reports are
/// lossy-by-design: only the newest position for a session needs persistence.
#[derive(Debug, Clone)]
pub struct PlaybackProgressUpdate {
    pub session_id: String,
    pub user_id: Uuid,
    pub item_id: i64,
    pub position_ticks: i64,
    pub run_time_ticks: Option<i64>,
    pub played_to_completion: Option<bool>,
    pub reported_at: chrono::DateTime<chrono::Utc>,
}

/// 文件系统事件（用于触发扫描）
#[derive(Debug, Clone)]
pub struct FsEvent {
    pub library_id: Option<i64>,
    pub path: std::path::PathBuf,
    pub kind: FsEventKind,
}

#[derive(Debug, Clone)]
pub enum FsEventKind {
    Created,
    Modified,
    Deleted,
    Renamed {
        from: std::path::PathBuf,
    },
    ManualRefresh,
    /// Execute a persisted ScheduledTaskService task. This bypasses filesystem
    /// debounce so manual task runs keep their own completion state.
    RunScheduledTask {
        key: String,
    },
}

/// WebSocket 消息，用于向客户端推送事件
#[derive(Debug, Clone, serde::Serialize)]
pub struct WsMessage {
    #[serde(rename = "MessageType")]
    pub message_type: String,
    #[serde(rename = "Data")]
    pub data: serde_json::Value,
    #[serde(rename = "MessageId")]
    pub message_id: String,
}

impl AppState {
    pub fn with_log_broadcast(mut self, log_broadcast_tx: Arc<broadcast::Sender<String>>) -> Self {
        self.log_broadcast_tx = log_broadcast_tx;
        self
    }

    pub fn with_posterizarr_dispatch(
        mut self,
        tx: mpsc::Sender<crate::posterizarr::PosterizarrDispatchEvent>,
    ) -> Self {
        self.posterizarr_dispatch_tx = Some(tx);
        self
    }

    pub fn emit_posterizarr_dispatch(&self, event: crate::posterizarr::PosterizarrDispatchEvent) {
        if let Some(tx) = &self.posterizarr_dispatch_tx
            && let Err(error) = tx.try_send(event)
        {
            tracing::warn!(
                item_id = error.into_inner().item_id,
                "Posterizarr queue unavailable"
            );
        }
    }

    pub fn broadcast_image_change(&self, item_id: i64) {
        self.broadcast_ws(WsMessage {
            message_type: "LibraryChanged".into(),
            data: serde_json::json!({
                "ItemsAdded": [], "ItemsRemoved": [], "ItemsUpdated": [item_id.to_string()],
                "FoldersAddedTo": [], "FoldersRemovedFrom": [], "IsEmpty": false,
            }),
            message_id: uuid::Uuid::new_v4().to_string(),
        });
    }

    pub fn with_webhook_sender(
        mut self,
        webhook_tx: mpsc::Sender<crate::webhook::WebhookEvent>,
    ) -> Self {
        self.webhook_tx = Some(webhook_tx);
        self
    }

    pub fn with_scrobble_sender(
        mut self,
        scrobble_tx: mpsc::Sender<crate::scrobble::ScrobbleEvent>,
    ) -> Self {
        self.scrobble_tx = Some(scrobble_tx);
        self
    }

    pub fn with_playback_reporting_queue(
        mut self,
        queue: crate::playback_reporting::PlaybackReportingQueue,
    ) -> Self {
        self.playback_reporting_queue = Some(queue);
        self
    }

    pub fn emit_playback_reporting(
        &self,
        event: crate::playback_reporting::PlaybackReportingEvent,
    ) {
        if let Some(queue) = self.playback_reporting_queue.as_ref() {
            let _ = queue.enqueue(event);
        }
    }

    pub fn sync_scrobble_active_users(&self, user_ids: impl IntoIterator<Item = Uuid>) {
        let next: std::collections::HashSet<Uuid> = user_ids.into_iter().collect();
        self.scrobble_active_users.retain(|uid| next.contains(uid));
        for uid in next {
            self.scrobble_active_users.insert(uid);
        }
    }

    pub fn has_active_scrobble_user(&self, user_id: Uuid) -> bool {
        self.scrobble_tx.is_some() && self.scrobble_active_users.contains(&user_id)
    }

    pub fn has_any_active_scrobble_users(&self) -> bool {
        self.scrobble_tx.is_some() && !self.scrobble_active_users.is_empty()
    }

    pub fn emit_scrobble(&self, event: crate::scrobble::ScrobbleEvent) {
        let Some(tx) = self.scrobble_tx.as_ref() else {
            return;
        };
        match event.user_id() {
            Some(uid) if !self.scrobble_active_users.contains(&uid) => return,
            None if self.scrobble_active_users.is_empty() => return,
            _ => {}
        }
        let kind = event.kind_label();
        if let Err(error) = tx.try_send(event) {
            match error {
                mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!(event = kind, "Scrobble event queue full; dropping event");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!(
                        event = kind,
                        "Scrobble event channel closed; skipping event"
                    );
                }
            }
        }
    }

    pub fn emit_scrobble_library_items(&self, library_id: i64, item_ids: Vec<i64>) {
        if item_ids.is_empty()
            || self.scrobble_tx.is_none()
            || self.scrobble_active_users.is_empty()
        {
            return;
        }
        self.emit_scrobble(crate::scrobble::ScrobbleEvent::LibraryItemsIdentified {
            library_id,
            item_ids,
        });
    }

    pub fn has_deleted_webhook_subscribers(&self) -> bool {
        self.webhook_tx.is_some()
            && self
                .webhook_has_deleted_subscribers
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_deleted_webhook_subscribers(&self, enabled: bool) {
        self.webhook_has_deleted_subscribers
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn emit_webhook(&self, event: crate::webhook::WebhookEvent) {
        let Some(tx) = self.webhook_tx.as_ref() else {
            return;
        };
        let event_id = event.event_id();
        if let Err(error) = tx.try_send(event) {
            match error {
                mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!(event = event_id, "Webhook event queue full; dropping event");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!(
                        event = event_id,
                        "Webhook event channel closed; skipping event"
                    );
                }
            }
        }
    }

    /// 向所有 WebSocket 客户端广播消息
    pub fn broadcast_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_broadcast_tx.send(json);
        }
    }

    /// Broadcast operational events only to administrator WebSockets.
    pub fn broadcast_admin_ws(&self, msg: WsMessage) {
        if let Ok(json) = serde_json::to_string(&msg) {
            let _ = self.ws_admin_broadcast_tx.send(json);
        }
    }
}
