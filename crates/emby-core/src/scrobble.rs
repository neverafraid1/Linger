//! Asynchronous event types feeding the Trakt / DuckLog scrobble dispatcher.

use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobblePlaybackKind {
    Start,
    Progress,
    Pause,
    Unpause,
    Stop,
}

#[derive(Debug, Clone)]
pub enum ScrobbleEvent {
    Playback {
        kind: ScrobblePlaybackKind,
        user_id: Uuid,
        item_id: i64,
        library_id: Option<i64>,
        session_id: String,
        play_session_id: Option<String>,
        position_ticks: Option<i64>,
        run_time_ticks: Option<i64>,
        played_to_completion: bool,
    },
    PlaystateChanged {
        user_id: Uuid,
        item_ids: Vec<i64>,
        library_id: Option<i64>,
        played: bool,
        occurred_at: DateTime<Utc>,
    },
    FavoriteChanged {
        user_id: Uuid,
        item_id: i64,
        library_id: Option<i64>,
        is_favorite: bool,
    },
    LibraryItemsIdentified {
        library_id: i64,
        item_ids: Vec<i64>,
    },
}

impl ScrobbleEvent {
    pub fn user_id(&self) -> Option<Uuid> {
        match self {
            Self::Playback { user_id, .. }
            | Self::PlaystateChanged { user_id, .. }
            | Self::FavoriteChanged { user_id, .. } => Some(*user_id),
            Self::LibraryItemsIdentified { .. } => None,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Playback {
                kind: ScrobblePlaybackKind::Start,
                ..
            } => "scrobble.start",
            Self::Playback {
                kind: ScrobblePlaybackKind::Progress,
                ..
            } => "scrobble.progress",
            Self::Playback {
                kind: ScrobblePlaybackKind::Pause,
                ..
            } => "scrobble.pause",
            Self::Playback {
                kind: ScrobblePlaybackKind::Unpause,
                ..
            } => "scrobble.unpause",
            Self::Playback {
                kind: ScrobblePlaybackKind::Stop,
                ..
            } => "scrobble.stop",
            Self::PlaystateChanged { played: true, .. } => "history.add",
            Self::PlaystateChanged { played: false, .. } => "history.remove",
            Self::FavoriteChanged {
                is_favorite: true, ..
            } => "favorite.add",
            Self::FavoriteChanged {
                is_favorite: false, ..
            } => "favorite.remove",
            Self::LibraryItemsIdentified { .. } => "sync.library_scan",
        }
    }
}
