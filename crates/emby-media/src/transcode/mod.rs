//! Transcode manager — manages FFmpeg subprocess lifecycle.
//!
//! Key design decisions:
//! - `kill_on_drop(true)` on all child processes prevents zombie processes
//! - Direct streams expose child stdout as a byte stream
//! - Active tasks tracked in a DashMap for cancellation support

mod hls;
mod lifecycle;
mod process;
mod reaper;
mod segment;
mod stream;

use process::*;
use reaper::*;

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use dashmap::DashMap;
use emby_core::concurrency::{DynamicGate, DynamicGatePermit, KeyedAsyncLocks};
use emby_core::error::{AppError, AppResult};
use futures_util::Stream;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr};
use tokio::sync::{Notify, RwLock, watch};
use tokio_util::io::ReaderStream;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::command::{TranscodeParams, build_hls_output_args, build_stream_args};
use crate::hardware::HardwareAccelerationCapabilities;
use crate::process::media_command;
use crate::strm::{redact_media_url, redact_media_urls_in_text};

fn is_remux_only_params(params: &TranscodeParams) -> bool {
    // Must mirror `command.rs`: `video_codec` `None | Some("copy")` emits
    // `-c:v copy`, `audio_codec` `Some("copy")` emits `-c:a copy`, and
    // streaming output always passes `-sn` (no subtitle burn-in).
    let video_copy = params
        .video_codec
        .as_deref()
        .is_none_or(|c| c.eq_ignore_ascii_case("copy"));
    let audio_copy = params
        .audio_codec
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("copy"));
    video_copy && audio_copy
}

fn ffmpeg_play_method(is_remux_only: bool) -> &'static str {
    if is_remux_only {
        "DirectStream"
    } else {
        "Transcode"
    }
}

/// Metadata about an active transcode task.
#[derive(Debug, Clone)]
pub struct TranscodeTaskInfo {
    pub session_id: String,
    pub user_id: Option<Uuid>,
    pub device_id: String,
    pub item_id: String,
    pub is_remux_only: bool,
    generation: Uuid,
}

fn caller_mismatch(
    owner_user_id: Option<Uuid>,
    owner_device_id: &str,
    caller_user_id: Uuid,
    caller_device_id: &str,
) -> bool {
    let device_differs = !owner_device_id.is_empty() && owner_device_id != caller_device_id;
    let user_differs = !caller_user_id.is_nil()
        && owner_user_id.is_some_and(|owner_uid| owner_uid != caller_user_id);
    device_differs || user_differs
}

struct ProcessControl {
    generation: Uuid,
    cancel_tx: watch::Sender<bool>,
    exit_rx: watch::Receiver<bool>,
}

/// The live process and retained HLS directories can belong to different
/// generations of the same play session.
#[derive(Default)]
struct StopTargets {
    active_generation: Option<Uuid>,
    outputs: Vec<HlsOutputTarget>,
}

struct HlsOutputTarget {
    storage_id: String,
    output_dir: PathBuf,
    generation: Uuid,
}

/// Cancels the backing FFmpeg process when Axum drops a direct-transcode body
/// after the client disconnects. This also covers a stalled remote input that
/// would not notice the closed stdout pipe until it produced another packet.
struct CancelOnDropStream<S> {
    inner: S,
    cancel_tx: watch::Sender<bool>,
}

impl<S> Stream for CancelOnDropStream<S>
where
    S: Stream + Unpin,
{
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

impl<S> Drop for CancelOnDropStream<S> {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}

/// Authorization and request-scope metadata captured when an HLS session starts,
/// allowing subsequent `.ts` segment fetches and `main.m3u8` refreshes to verify
/// ownership in memory without hitting PostgreSQL unless epochs advance.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HlsRequestMetadata {
    pub requested_item_id: String,
    pub media_source_id: Option<String>,
    pub access_epoch: u64,
    pub catalog_epoch: u64,
}

struct HlsSegmentName<'a> {
    storage_id: &'a str,
    file_name: &'a str,
}

impl<'a> HlsSegmentName<'a> {
    fn parse(file_name: &'a str) -> Option<Self> {
        let (storage_id, _) = file_name.split_once('_')?;
        (storage_id.len() == 32
            && storage_id.bytes().all(|b| b.is_ascii_hexdigit())
            && !file_name.contains(['/', '\\']))
        .then_some(Self {
            storage_id,
            file_name,
        })
    }
}

struct HlsAccessContext {
    device_id: String,
    item_id: String,
    user_id: String,
    requested_item_id: String,
    media_source_id: Option<String>,
    catalog_epoch: u64,
    access_epoch: AtomicU64,
}

impl HlsAccessContext {
    fn new(
        device_id: String,
        item_id: String,
        user_id: String,
        meta: HlsRequestMetadata,
    ) -> Arc<Self> {
        Arc::new(Self {
            device_id,
            item_id,
            user_id,
            requested_item_id: meta.requested_item_id,
            media_source_id: meta.media_source_id,
            catalog_epoch: meta.catalog_epoch,
            access_epoch: AtomicU64::new(meta.access_epoch),
        })
    }

    fn request_snapshot(&self) -> HlsRequestMetadata {
        HlsRequestMetadata {
            requested_item_id: self.requested_item_id.clone(),
            media_source_id: self.media_source_id.clone(),
            catalog_epoch: self.catalog_epoch,
            access_epoch: self.access_epoch.load(Ordering::Acquire),
        }
    }

    fn matches(&self, meta: &HlsRequestMetadata) -> bool {
        self.requested_item_id == meta.requested_item_id
            && self.media_source_id == meta.media_source_id
            && self.catalog_epoch == meta.catalog_epoch
            && self.access_epoch.load(Ordering::Acquire) == meta.access_epoch
    }
}

#[derive(Clone)]
struct HlsOutputInfo {
    session_id: String,
    generation: Uuid,
    access: Arc<HlsAccessContext>,
    is_remux_only: bool,
    output_dir: PathBuf,
    last_access_unix: Arc<AtomicI64>,
    completed_at_unix: Arc<AtomicI64>,
    completed_successfully: Arc<AtomicBool>,
}

/// Byte stream backed by a direct-transcode FFmpeg child's stdout.
/// Dropping the stream cancels the child; `wait_for_unexpected_failure` lets
/// callers detect an early non-zero exit (excluding cancellation) before
/// returning HTTP 200 headers.
pub struct DirectTranscodeStream {
    inner: CancelOnDropStream<ReaderStream<tokio::process::ChildStdout>>,
    exit_rx: watch::Receiver<bool>,
    exit_failed: Arc<AtomicBool>,
}

impl DirectTranscodeStream {
    /// Wait briefly for the backing FFmpeg process to finish reaping after
    /// stdout closes and return `true` only when it exited non-zero without
    /// being cancelled.
    pub async fn wait_for_unexpected_failure(&mut self, timeout: Duration) -> bool {
        let _ = tokio::time::timeout(timeout, self.exit_rx.wait_for(|done| *done)).await;
        self.exit_failed.load(Ordering::Acquire)
    }
}

impl Stream for DirectTranscodeStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// Ownership metadata for a tracked HLS segment used when `access_epoch`
/// advances and the HTTP route must revalidate DB ACL and playback policy.
#[derive(Debug, Clone)]
pub struct HlsSegmentOwnerMeta {
    pub storage_id: String,
    pub session_id: String,
    pub item_id: String,
    pub request_meta: HlsRequestMetadata,
}

#[derive(Clone)]
struct HlsSessionInfo {
    storage_id: String,
    access: Arc<HlsAccessContext>,
    params: TranscodeParams,
    /// True when this session was started via runtime HW-to-software fallback.
    /// Subsequent playlist refreshes keep reusing this software session even
    /// while global hardware acceleration remains enabled.
    fell_back_to_software: bool,
    playlist_path: PathBuf,
    exit_tx: watch::Sender<bool>,
    exit_failed: Arc<AtomicBool>,
}

impl HlsSessionInfo {
    fn handle(&self) -> HlsSessionHandle {
        HlsSessionHandle {
            playlist_path: self.playlist_path.clone(),
            exit_rx: self.exit_tx.subscribe(),
            exit_failed: Arc::clone(&self.exit_failed),
        }
    }

    fn matches_params(&self, mut candidate: TranscodeParams) -> bool {
        if self.fell_back_to_software {
            candidate.hw_accel = self.params.hw_accel;
        }
        self.params == candidate
    }
}

/// Handle returned when an HLS transcode session starts or is reused.
/// `exit_rx` transitions to `true` as soon as the backing FFmpeg process exits
/// so callers waiting for the playlist fail fast instead of polling until timeout.
#[derive(Debug, Clone)]
pub struct HlsSessionHandle {
    pub playlist_path: PathBuf,
    pub exit_rx: watch::Receiver<bool>,
    /// Set to `true` before `exit_rx` flips when FFmpeg exits non-zero without
    /// being cancelled.
    pub exit_failed: Arc<AtomicBool>,
}

const HLS_IDLE_RETENTION: Duration = Duration::from_secs(30 * 60);
const FAILED_HLS_IDLE_RETENTION: Duration = Duration::from_secs(60);
// An active HLS client requests a segment every few seconds. If no segment or
// matching playlist has been touched for this long, the client has gone away
// or FFmpeg is stuck before producing output. Release the scarce transcode
// slot instead of retaining it forever.
const ACTIVE_HLS_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const HLS_REAPER_INTERVAL: Duration = Duration::from_secs(30);
const FFMPEG_STDERR_TAIL_LIMIT: usize = 32 * 1024;

/// Manages active FFmpeg transcode processes.
pub struct TranscodeManager {
    /// Active tasks: play_session_id → task info
    pub active_tasks: Arc<DashMap<String, TranscodeTaskInfo>>,
    /// Cancellation handles for active FFmpeg child processes.
    process_controls: Arc<DashMap<String, ProcessControl>>,
    /// Opaque HLS storage id -> output ownership and lifecycle metadata.
    hls_outputs: Arc<DashMap<String, HlsOutputInfo>>,
    /// Current HLS output per client play session.  A media playlist is
    /// fetched repeatedly by HLS clients, so this prevents every refresh from
    /// spawning a replacement FFmpeg process.
    hls_sessions: Arc<DashMap<String, HlsSessionInfo>>,
    /// Serializes direct/HLS starts and stops within a play session. Weak
    /// entries expire automatically when cancelled or finished requests drop.
    session_locks: Arc<KeyedAsyncLocks<String>>,
    /// Keep snapshots from observing a partially published generation across
    /// the process and HLS maps. Held only for synchronous registry updates.
    registry_lock: Mutex<()>,
    /// Starts a single output reaper lazily from the first HLS request.
    hls_reaper_started: Arc<AtomicBool>,
    /// Wakes the HLS reaper whenever a new output directory is tracked, so
    /// the reaper sleeps completely with zero wakeups while no HLS outputs exist.
    hls_reaper_notify: Arc<Notify>,
    /// Shared dynamic capacity across direct-stream and HLS FFmpeg processes.
    transcode_slots: Arc<DynamicGate>,
    /// Path to the ffmpeg binary fixed at startup.
    ffmpeg_path: PathBuf,
    /// One backend selected by the startup/runtime self-test. `None` keeps the
    /// complete transcode chain on the CPU.
    hardware_acceleration: Arc<RwLock<Option<HardwareAccelerationCapabilities>>>,
    /// Directory for HLS segment files
    transcode_dir: PathBuf,
}

impl TranscodeManager {
    pub fn new(ffmpeg_path: impl Into<PathBuf>, transcode_dir: impl Into<PathBuf>) -> Self {
        Self::with_max_concurrent(ffmpeg_path, transcode_dir, 5)
    }

    pub fn with_max_concurrent(
        ffmpeg_path: impl Into<PathBuf>,
        transcode_dir: impl Into<PathBuf>,
        max_concurrent_transcodes: usize,
    ) -> Self {
        Self {
            active_tasks: Arc::new(DashMap::new()),
            process_controls: Arc::new(DashMap::new()),
            hls_outputs: Arc::new(DashMap::new()),
            hls_sessions: Arc::new(DashMap::new()),
            session_locks: Arc::new(KeyedAsyncLocks::default()),
            registry_lock: Mutex::new(()),
            hls_reaper_started: Arc::new(AtomicBool::new(false)),
            hls_reaper_notify: Arc::new(Notify::new()),
            transcode_slots: Arc::new(DynamicGate::new(max_concurrent_transcodes)),
            ffmpeg_path: ffmpeg_path.into(),
            hardware_acceleration: Arc::new(RwLock::new(None)),
            transcode_dir: transcode_dir.into(),
        }
    }

    fn acquire_transcode_slot(&self) -> AppResult<DynamicGatePermit> {
        self.transcode_slots
            .try_acquire()
            .ok_or_else(transcode_capacity_error)
    }

    fn lock_registry(&self) -> MutexGuard<'_, ()> {
        self.registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn acquire_replacement_transcode_slot(&self) -> AppResult<DynamicGatePermit> {
        self.transcode_slots
            .acquire_with_timeout(Duration::from_secs(2))
            .await
            .ok_or_else(transcode_capacity_error)
    }

    /// Called under the session lock, after checking ownership and playlist reuse.
    /// Both kinds of replacement must retire any retained VOD playlists.
    async fn begin_generation(
        &self,
        session_id: &str,
        device_id: &str,
    ) -> AppResult<DynamicGatePermit> {
        let mut snapshot = self.stop_snapshot(Some(session_id), None, Some(device_id));
        let Some(targets) = snapshot.remove(session_id) else {
            return self.acquire_transcode_slot();
        };
        self.stop_locked(session_id, targets).await;
        self.acquire_replacement_transcode_slot().await
    }

    /// Hot-updates the maximum concurrent transcode slots without restarting
    /// or interrupting active streams.
    pub fn set_max_concurrent(&self, max_concurrent_transcodes: usize) {
        self.transcode_slots.set_limit(max_concurrent_transcodes);
    }

    pub fn max_concurrent(&self) -> usize {
        self.transcode_slots.limit()
    }

    /// Infers the active playback method (`"DirectStream"` for remux-only copy
    /// sessions, `"Transcode"` otherwise) when an active FFmpeg task or live
    /// HLS VOD output exists for the given play session / device / item.
    pub fn active_play_method(
        &self,
        play_session_id: Option<&str>,
        device_id: &str,
        item_id: Option<&str>,
    ) -> Option<&'static str> {
        let play_session_id = play_session_id.map(str::trim).filter(|s| !s.is_empty());
        let device_id = device_id.trim();
        if play_session_id.is_none() && device_id.is_empty() {
            return None;
        }
        let matches_device_item = |device: &str, item: &str| {
            (device_id.is_empty() || device == device_id) && item_id.is_none_or(|id| item == id)
        };

        if let Some(ps_id) = play_session_id {
            if let Some(task) = self.active_tasks.get(ps_id)
                && matches_device_item(&task.device_id, &task.item_id)
            {
                return Some(ffmpeg_play_method(task.is_remux_only));
            }
        } else {
            for entry in self.active_tasks.iter() {
                let task = entry.value();
                if matches_device_item(&task.device_id, &task.item_id) {
                    return Some(ffmpeg_play_method(task.is_remux_only));
                }
            }
        }

        // An explicit PlaySessionId must also match the HLS output, even on the same device.
        for entry in self.hls_outputs.iter() {
            let out = entry.value();
            if play_session_id.is_none_or(|id| out.session_id == id)
                && matches_device_item(&out.access.device_id, &out.access.item_id)
                && (out.completed_at_unix.load(Ordering::Relaxed) == 0
                    || out.completed_successfully.load(Ordering::Relaxed))
            {
                return Some(ffmpeg_play_method(out.is_remux_only));
            }
        }
        None
    }

    pub async fn refresh_hardware_acceleration(&self, preference: &str) {
        let preference = emby_core::config::normalize_hardware_acceleration(preference);
        let capabilities =
            crate::hardware::detect_hardware_acceleration(&self.ffmpeg_path, preference).await;
        match capabilities {
            Some(ref caps) => tracing::info!(
                backend = caps.backend.as_str(),
                codecs = ?caps.video_codecs,
                "Hardware transcoding updated"
            ),
            None if preference == "none" => {
                tracing::info!("Hardware transcoding disabled via settings")
            }
            None => tracing::warn!(
                preference,
                "No usable hardware acceleration device found; software transcoding will be used"
            ),
        }
        self.set_hardware_acceleration(capabilities).await;
    }

    pub async fn set_hardware_acceleration(
        &self,
        capabilities: Option<HardwareAccelerationCapabilities>,
    ) {
        *self.hardware_acceleration.write().await = capabilities;
    }

    pub async fn hardware_backend_for_codec(
        &self,
        codec: &str,
    ) -> Option<crate::hardware::HardwareAcceleration> {
        let guard = self.hardware_acceleration.read().await;
        let caps = guard.as_ref()?;
        caps.supports_video_codec(codec).then_some(caps.backend)
    }

    pub async fn hardware_acceleration(&self) -> Option<HardwareAccelerationCapabilities> {
        self.hardware_acceleration.read().await.clone()
    }
}

fn transcode_capacity_error() -> AppError {
    AppError::plain_text_status(503, "Transcode capacity reached. Please try again shortly.")
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
