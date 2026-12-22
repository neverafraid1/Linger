//! Lightweight strongly-typed events published to the asynchronous Webhook
//! dispatcher via `AppState::emit_webhook`.

use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackWebhookKind {
    Start,
    Pause,
    Unpause,
    Stop,
}

impl PlaybackWebhookKind {
    pub fn event_id(self) -> &'static str {
        match self {
            Self::Start => "playback.start",
            Self::Pause => "playback.pause",
            Self::Unpause => "playback.unpause",
            Self::Stop => "playback.stop",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemUserDataWebhookKind {
    MarkPlayed,
    MarkUnplayed,
    Rate,
}

impl ItemUserDataWebhookKind {
    pub fn event_id(self) -> &'static str {
        match self {
            Self::MarkPlayed => "item.markplayed",
            Self::MarkUnplayed => "item.markunplayed",
            Self::Rate => "item.rate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserWebhookKind {
    Authenticated,
    AuthenticationFailed,
    Created,
    Deleted,
    PasswordChanged,
    PolicyUpdated,
}

impl UserWebhookKind {
    pub fn event_id(self) -> &'static str {
        match self {
            Self::Authenticated => "user.authenticated",
            Self::AuthenticationFailed => "user.authenticationfailed",
            Self::Created => "user.created",
            Self::Deleted => "user.deleted",
            Self::PasswordChanged => "user.passwordchanged",
            Self::PolicyUpdated => "user.policyupdated",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWebhookKind {
    Completed,
    Failed,
    Cancelled,
}

impl TaskWebhookKind {
    pub fn event_id(self) -> &'static str {
        match self {
            Self::Completed => "scheduledtasks.completed",
            Self::Failed => "scheduledtasks.failed",
            Self::Cancelled => "scheduledtasks.cancelled",
        }
    }
}

/// Snapshot captured before deleting a catalog row so `library.deleted`
/// payloads retain full Emby/MoviePilot item identity after removal.
#[derive(Debug, Clone)]
pub struct DeletedItemSummary {
    pub public_id: i64,
    pub name: String,
    pub item_type: String,
    pub path: Option<String>,
    pub series_id: Option<i64>,
    pub season_id: Option<i64>,
    pub series_name: Option<String>,
    pub parent_index_number: Option<i32>,
    pub index_number: Option<i32>,
    pub production_year: Option<i32>,
    pub run_time_ticks: Option<i64>,
    pub provider_ids: Value,
}

#[derive(Debug, Clone)]
pub enum WebhookEvent {
    LibraryNew {
        library_id: Uuid,
        item_ids: Vec<Uuid>,
    },
    LibraryDeleted {
        library_id: Uuid,
        items: Vec<DeletedItemSummary>,
    },
    Playback {
        kind: PlaybackWebhookKind,
        user_id: Option<Uuid>,
        item_id: Uuid,
        library_id: Option<Uuid>,
        session_id: String,
        device_id: String,
        position_ticks: Option<i64>,
        played_to_completion: bool,
        play_session_id: Option<String>,
        media_source_id: Option<String>,
    },
    ItemUserData {
        kind: ItemUserDataWebhookKind,
        user_id: Uuid,
        item_id: Uuid,
        library_id: Option<Uuid>,
        device_id: String,
        is_favorite: Option<bool>,
    },
    User {
        kind: UserWebhookKind,
        user_id: Option<Uuid>,
        user_name: String,
        device_name: Option<String>,
        client_name: Option<String>,
        device_id: Option<String>,
        remote_end_point: Option<String>,
    },
    ScheduledTask {
        kind: TaskWebhookKind,
        task_id: String,
        task_name: String,
        task_key: String,
        error_message: Option<String>,
    },
    AdminNotification {
        name: String,
        description: String,
        image_url: Option<String>,
        url: Option<String>,
        level: String,
    },
    SystemStartup,
}

impl WebhookEvent {
    pub fn event_id(&self) -> &'static str {
        match self {
            Self::LibraryNew { .. } => "library.new",
            Self::LibraryDeleted { .. } => "library.deleted",
            Self::Playback { kind, .. } => kind.event_id(),
            Self::ItemUserData { kind, .. } => kind.event_id(),
            Self::User { kind, .. } => kind.event_id(),
            Self::ScheduledTask { kind, .. } => kind.event_id(),
            Self::AdminNotification { .. } => "notifications.admin",
            Self::SystemStartup => "system.serverstartup",
        }
    }
}
