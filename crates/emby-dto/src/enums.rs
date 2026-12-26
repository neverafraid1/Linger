//! Enum types used by Emby API DTOs.

use serde::{Deserialize, Serialize};

/// Emby enum: `DayOfWeek`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum DayOfWeek {
    #[default]
    Sunday,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
}

/// Emby enum: `ExtendedVideoSubTypes`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ExtendedVideoSubTypes {
    #[default]
    None,
    Hdr10,
    HyperLogGamma,
    Hdr10Plus0,
    DoviProfile02,
    DoviProfile10,
    DoviProfile22,
    DoviProfile30,
    DoviProfile42,
    DoviProfile50,
    DoviProfile61,
    DoviProfile76,
    DoviProfile81,
    DoviProfile82,
    DoviProfile83,
    DoviProfile84,
    DoviProfile85,
    DoviProfile92,
}

/// Emby enum: `ExtendedVideoTypes`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ExtendedVideoTypes {
    #[default]
    None,
    Hdr10,
    Hdr10Plus,
    HyperLogGamma,
    DolbyVision,
}

/// Emby enum: `LocationType`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum LocationType {
    #[default]
    FileSystem,
    Virtual,
}

/// Emby enum: `MarkerType`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MarkerType {
    #[default]
    Chapter,
    IntroStart,
    IntroEnd,
    CreditsStart,
}

/// Emby enum: `MediaProtocol`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MediaProtocol {
    #[default]
    File,
    Http,
    Rtmp,
    Rtsp,
    Udp,
    Rtp,
    Ftp,
    Mms,
}

impl MediaProtocol {
    /// Emby has no catch-all URL protocol. Represent custom schemes as
    /// remote Http for catalog compatibility, never as local files.
    pub fn for_path(path: &str) -> Self {
        let Some((scheme, _)) = path.trim_start().split_once("://") else {
            return Self::File;
        };
        match scheme.to_ascii_lowercase().as_str() {
            "rtmp" => Self::Rtmp,
            "rtsp" => Self::Rtsp,
            "udp" => Self::Udp,
            "rtp" => Self::Rtp,
            "ftp" => Self::Ftp,
            "mms" => Self::Mms,
            _ => Self::Http,
        }
    }

    pub fn is_remote(&self) -> bool {
        *self != Self::File
    }
}

/// Emby enum: `MediaSourceType`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MediaSourceType {
    #[default]
    Default,
    Grouping,
    Placeholder,
}

/// Emby enum: `MediaStreamType`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MediaStreamType {
    #[default]
    Unknown,
    Audio,
    Video,
    Subtitle,
    EmbeddedImage,
    Attachment,
    Data,
}

/// Emby enum: `MetadataFields`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MetadataFields {
    #[default]
    Cast,
    Genres,
    ProductionLocations,
    Studios,
    Tags,
    Name,
    Overview,
    Runtime,
    OfficialRating,
    Collections,
    ChannelNumber,
    SortName,
    OriginalTitle,
    SortIndexNumber,
    SortParentIndexNumber,
    CommunityRating,
    CriticRating,
    Tagline,
    Composers,
    Artists,
    AlbumArtists,
}

/// Emby enum: `PlayMethod`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PlayMethod {
    #[default]
    Transcode,
    DirectStream,
    DirectPlay,
}

/// Emby enum: `ProgressEvent`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ProgressEvent {
    #[default]
    TimeUpdate,
    Pause,
    Unpause,
    VolumeChange,
    RepeatModeChange,
    AudioTrackChange,
    SubtitleTrackChange,
    PlaylistItemMove,
    PlaylistItemRemove,
    PlaylistItemAdd,
    QualityChange,
    StateChange,
    SubtitleOffsetChange,
    PlaybackRateChange,
    ShuffleChange,
    SleepTimerChange,
}

/// Emby enum: `RepeatMode`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum RepeatMode {
    #[default]
    RepeatNone,
    RepeatAll,
    RepeatOne,
}

/// Emby enum: `SubtitleDeliveryMethod`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SubtitleDeliveryMethod {
    #[default]
    Encode,
    Embed,
    External,
    Hls,
    VideoSideData,
}

/// Emby enum: `SubtitleLocationType`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SubtitleLocationType {
    #[default]
    InternalStream,
    VideoSideData,
}

/// Emby enum: `TransportStreamTimestamp`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum TransportStreamTimestamp {
    #[default]
    None,
    Zero,
    Valid,
}

/// Emby enum: `Video3DFormat`
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum Video3DFormat {
    #[default]
    HalfSideBySide,
    FullSideBySide,
    FullTopAndBottom,
    HalfTopAndBottom,
    MVC,
}
