//! Media probe engine — extracts technical metadata from media files using ffmpeg-sys-next.
//!
//! All FFI calls are wrapped in `tokio::task::spawn_blocking` to avoid blocking
//! the async runtime. Concurrent probes are limited by a Semaphore.

mod codec;
mod native;
mod parse;
mod pipeline;
mod sidecar;

use codec::*;
use native::*;
pub use parse::*;
pub use pipeline::*;
pub use sidecar::*;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use emby_core::error::{AppError, AppResult};
use emby_dto::enums::{MediaProtocol, MediaSourceType, MediaStreamType, SubtitleDeliveryMethod};
use emby_dto::media_source::{MediaSourceInfo, MediaStream};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::command::{REMOTE_IO_TIMEOUT_MICROS, supports_rw_timeout};
use crate::strm::MediaSource;
use crate::strm::redact_media_url;

const MAX_MEDIAINFO_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum wall-clock duration allowed for an in-process libavformat probe
/// (covers both local/FUSE/SMB mounts and remote URLs via `AVIOInterruptCB`).
pub const MEDIA_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Returns `true` when `error` originated from our probe interrupt timeout.
pub fn is_probe_timeout_error(error: &AppError) -> bool {
    matches!(
        error,
        AppError::MediaProbeError { reason, .. } if reason.contains("timed out")
    )
}

/// Extracted media information from a probe operation.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub source_info: MediaSourceInfo,
}

/// Both scan and playback now return the underlying result directly.
pub type ResolvedProbe = ProbeResult;

pub fn media_info_facts_are_complete(is_remote: bool, size: i64, has_audio_or_video: bool) -> bool {
    has_audio_or_video && (is_remote || size > 0)
}

fn contains_av_stream(streams: &[MediaStream]) -> bool {
    streams.iter().any(|stream| {
        matches!(
            stream.stream_type,
            Some(MediaStreamType::Video | MediaStreamType::Audio)
        )
    })
}

impl ProbeResult {
    pub fn has_av_stream(&self) -> bool {
        contains_av_stream(&self.source_info.media_streams)
    }

    /// True when the probe result has at least one usable video or audio stream
    /// (and, for local files, a positive byte size). Remote STRM origins may
    /// legitimately omit `Content-Length` or container bitrate, so requiring
    /// them would cause an infinite live re-probe loop.
    pub fn is_complete_for_playback(&self) -> bool {
        media_info_facts_are_complete(
            self.source_info.is_remote,
            self.source_info.size.unwrap_or(0),
            self.has_av_stream(),
        )
    }

    /// Convert this technical probe result into database-ready column values
    /// shared by scan ingestion, playback probing, and manual refreshes.
    pub fn to_db_fields(&self) -> emby_core::media_info::ProbedMediaFields {
        let source_info = &self.source_info;
        let video_stream = source_info
            .media_streams
            .iter()
            .find(|stream| stream.stream_type == Some(MediaStreamType::Video));
        let video_codec = video_stream.and_then(|stream| stream.codec.clone());
        let audio_codec = source_info
            .media_streams
            .iter()
            .find(|stream| stream.stream_type == Some(MediaStreamType::Audio))
            .and_then(|stream| stream.codec.clone());
        let has_av_stream = self.has_av_stream();
        let media_streams = serde_json::to_value(&source_info.media_streams)
            .unwrap_or_else(|_| serde_json::json!([]));
        let media_sources = Value::Array(vec![
            serde_json::to_value(source_info).unwrap_or_else(|_| serde_json::json!({})),
        ]);

        emby_core::media_info::ProbedMediaFields {
            media_sources,
            media_streams,
            video_codec,
            audio_codec,
            width: video_stream.and_then(|stream| stream.width),
            height: video_stream.and_then(|stream| stream.height),
            frame_rate: video_stream.and_then(|stream| stream.average_frame_rate),
            container: source_info.container.clone(),
            size: source_info.size,
            bitrate: source_info.bitrate,
            run_time_ticks: self.source_info.run_time_ticks,
            has_av_stream,
        }
    }
}

/// Caller intent driving unified sidecar lookup, gating, remote throttling,
/// probing, and optional sidecar persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeIntent {
    /// Background library scan (respects remote STRM opt-in, global probe gate,
    /// and shared remote STRM interval pacer).
    Scan,
    /// Interactive client playback (never delayed by background scan gates or
    /// remote STRM batch pacing).
    Playback,
    /// Administrator manual refresh (reads sidecar if enabled, respects global
    /// probe gate).
    ManualRefresh,
    /// Administrator forced refresh (bypasses sidecar cache and always re-probes
    /// live media, then updates persisted sidecar if configured).
    ForceRefresh,
}

/// Strategy & resource parameters for [`resolve_media_probe`].
pub struct MediaProbeRequest<'a> {
    pub intent: ProbeIntent,
    pub source: &'a MediaSource,
    pub media_path: Option<&'a Path>,
    pub data_dir: &'a Path,
    pub prefer_sidecar: bool,
    pub persist_mode: emby_core::state::MediaInfoPersistMode,
    pub allow_live_probe: bool,
    pub allow_remote_strm_probe: bool,
    pub remote_strm_interval_ms: u64,
    pub probe_semaphore: &'a Arc<Semaphore>,
    pub background_cpu_budget: Option<&'a Arc<Semaphore>>,
    pub background_probe_gate: Option<&'a Arc<emby_core::concurrency::DynamicGate>>,
    pub remote_strm_throttle: Option<&'a Arc<emby_core::concurrency::RemoteStrmThrottle>>,
    /// Optional scanner-discovered sibling sidecar hint:
    /// - `None`: caller did not pre-scan the directory; probe standard sibling paths.
    /// - `Some(None)`: directory scan proved no sibling sidecar exists (avoids redundant FUSE `stat`s).
    /// - `Some(Some(path))`: exact sibling sidecar discovered during directory walk.
    pub known_sibling_sidecar: Option<Option<&'a Path>>,
    /// Whether to check the central `{data_dir}/mediainfo/...` mirror.
    pub check_central_sidecar: bool,
    /// Pre-known local disk file size (when caller already stat'd the file).
    pub known_local_file_size: Option<i64>,
}

/// Generate a deterministic source ID from the input path/URL.
fn generate_source_id(input: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    input.hash(&mut h);
    format!("{:016x}", h.finish())
}

#[cfg(test)]
mod tests;
