//! Transcode manager — manages FFmpeg subprocess lifecycle.
//!
//! Key design decisions:
//! - `kill_on_drop(true)` on all child processes prevents zombie processes
//! - stdout is bridged to axum's Body for streaming
//! - Active tasks tracked in a DashMap for cancellation support

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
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

use crate::command::{TranscodeParams, build_hls_args, build_stream_args};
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
    pub device_id: String,
    pub item_id: String,
    pub is_remux_only: bool,
    generation: Uuid,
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

#[derive(Clone)]
struct HlsOutputInfo {
    session_id: String,
    device_id: String,
    generation: Uuid,
    item_id: String,
    user_id: String,
    request_meta: HlsRequestMetadata,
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

#[derive(Clone)]
struct HlsSessionInfo {
    storage_id: String,
    item_id: String,
    user_id: String,
    request_meta: HlsRequestMetadata,
    params: TranscodeParams,
    /// True when this session was started via runtime HW-to-software fallback.
    /// Subsequent playlist refreshes keep reusing this software session even
    /// while global hardware acceleration remains enabled.
    fell_back_to_software: bool,
    playlist_path: PathBuf,
    exit_tx: watch::Sender<bool>,
    exit_failed: Arc<AtomicBool>,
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

    /// Called under the session lock, after checking for playlist reuse.
    /// Both kinds of replacement must retire any retained VOD playlists.
    async fn begin_generation(
        &self,
        session_id: &str,
        device_id: &str,
    ) -> AppResult<DynamicGatePermit> {
        let mut snapshot = self.stop_snapshot(Some(session_id), Some(device_id));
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
                && matches_device_item(&out.device_id, &out.item_id)
                && (out.completed_at_unix.load(Ordering::Relaxed) == 0
                    || out.completed_successfully.load(Ordering::Relaxed))
            {
                return Some(ffmpeg_play_method(out.is_remux_only));
            }
        }
        None
    }

    pub async fn set_hardware_acceleration(
        &self,
        capabilities: Option<HardwareAccelerationCapabilities>,
    ) {
        *self.hardware_acceleration.write().await = capabilities;
    }

    pub async fn hardware_acceleration(&self) -> Option<HardwareAccelerationCapabilities> {
        self.hardware_acceleration.read().await.clone()
    }

    /// Start a direct stream transcode and return a byte stream.
    /// The stream is backed by FFmpeg's stdout.
    pub async fn start_stream(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
    ) -> AppResult<DirectTranscodeStream> {
        let session_lock = self.session_locks.lock_for(session_id.clone());
        let _gate = session_lock.lock().await;
        let permit = self.begin_generation(&session_id, &device_id).await?;
        let args = build_stream_args(&params);
        debug!("FFmpeg stream args: {:?}", redacted_ffmpeg_args(&args));

        let mut command = media_command(&self.ffmpeg_path);
        command
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| AppError::TranscodeError(format!("Failed to spawn FFmpeg: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::TranscodeError("FFmpeg stdout unavailable".into()))?;

        // Spawn stderr monitor
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_monitor(stderr, session_id.clone(), "stream");
        }

        let is_remux_only = is_remux_only_params(&params);
        let exit_failed = Arc::new(AtomicBool::new(false));
        let _registration = self.lock_registry();
        let (cancel_tx, exit_rx) = self.track_child(
            child,
            TranscodeTaskInfo {
                session_id,
                device_id,
                item_id,
                is_remux_only,
                generation: Uuid::new_v4(),
            },
            None,
            None,
            Some(Arc::clone(&exit_failed)),
            permit,
        );

        Ok(DirectTranscodeStream {
            inner: CancelOnDropStream {
                inner: ReaderStream::with_capacity(stdout, 256 * 1024),
                cancel_tx,
            },
            exit_rx,
            exit_failed,
        })
    }

    /// Start an HLS transcode. Returns the playlist path and a process-exit watch receiver.
    pub async fn start_hls(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
    ) -> AppResult<HlsSessionHandle> {
        self.start_hls_inner(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            false,
        )
        .await
    }

    /// Start a single-attempt software fallback HLS transcode after a hardware
    /// transcode exited unexpectedly before producing a playlist. Marks the
    /// session so subsequent `main.m3u8` refreshes reuse this software session
    /// instead of restarting the failing hardware encoder.
    pub async fn start_hls_software_fallback(
        &self,
        mut params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
    ) -> AppResult<HlsSessionHandle> {
        params.hw_accel = None;
        self.start_hls_inner(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_hls_inner(
        &self,
        params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
        fell_back_to_software: bool,
    ) -> AppResult<HlsSessionHandle> {
        self.ensure_hls_reaper();
        let session_lock = self.session_locks.lock_for(session_id.clone());
        let _gate = session_lock.lock().await;
        self.start_hls_locked(
            params,
            session_id,
            device_id,
            item_id,
            user_id,
            request_meta,
            fell_back_to_software,
        )
        .await
    }

    /// Cheap lock-free probe used before checking whether a `main.m3u8` refresh
    /// can reuse an active/completed HLS session without querying the database.
    pub fn has_hls_session(&self, session_id: &str) -> bool {
        self.hls_sessions.contains_key(session_id)
    }

    /// Attempt to reuse an existing HLS session purely in memory when the
    /// request metadata (item, media source, permission/catalog epochs),
    /// device/user ownership, and request/encoder transcode parameters match.
    pub fn try_reuse_hls_session(
        &self,
        session_id: &str,
        device_id: &str,
        user_id: &str,
        request_meta: &HlsRequestMetadata,
        candidate_params: &TranscodeParams,
    ) -> Option<HlsSessionHandle> {
        let existing = self.hls_sessions.get(session_id)?;
        if existing.user_id != user_id || existing.request_meta != *request_meta {
            return None;
        }
        let mut normalized = candidate_params.clone();
        normalized.input = existing.params.input.clone();
        normalized.source_video_codec = existing.params.source_video_codec.clone();
        if existing.fell_back_to_software {
            normalized.hw_accel = existing.params.hw_accel;
        }
        if existing.params != normalized {
            return None;
        }
        let output = self.hls_outputs.get(&existing.storage_id)?;
        if output.device_id != device_id {
            return None;
        }
        output
            .last_access_unix
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        Some(HlsSessionHandle {
            playlist_path: existing.playlist_path.clone(),
            exit_rx: existing.exit_tx.subscribe(),
            exit_failed: Arc::clone(&existing.exit_failed),
        })
    }

    fn ensure_hls_reaper(&self) {
        if self
            .hls_reaper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let outputs = Arc::downgrade(&self.hls_outputs);
        let sessions = Arc::downgrade(&self.hls_sessions);
        let controls = Arc::downgrade(&self.process_controls);
        let notify = Arc::downgrade(&self.hls_reaper_notify);
        tokio::spawn(async move {
            loop {
                let (Some(outputs_arc), Some(sessions_arc), Some(controls_arc), Some(notify_arc)) = (
                    outputs.upgrade(),
                    sessions.upgrade(),
                    controls.upgrade(),
                    notify.upgrade(),
                ) else {
                    return;
                };
                if outputs_arc.is_empty() {
                    let notified = notify_arc.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if outputs_arc.is_empty() {
                        drop((outputs_arc, sessions_arc, controls_arc));
                        notified.await;
                        continue;
                    }
                }
                drop((outputs_arc, sessions_arc, controls_arc, notify_arc));
                tokio::time::sleep(HLS_REAPER_INTERVAL).await;
                let (Some(outputs), Some(sessions), Some(controls)) =
                    (outputs.upgrade(), sessions.upgrade(), controls.upgrade())
                else {
                    return;
                };
                reap_hls_outputs(
                    &outputs,
                    &sessions,
                    &controls,
                    chrono::Utc::now().timestamp(),
                )
                .await;
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_hls_locked(
        &self,
        mut params: TranscodeParams,
        session_id: String,
        device_id: String,
        item_id: String,
        user_id: String,
        request_meta: HlsRequestMetadata,
        fell_back_to_software: bool,
    ) -> AppResult<HlsSessionHandle> {
        if let Some(existing) = self.hls_sessions.get(&session_id)
            && existing.item_id == item_id
            && existing.user_id == user_id
            && {
                let mut normalized = params.clone();
                if existing.fell_back_to_software {
                    normalized.hw_accel = existing.params.hw_accel;
                }
                existing.params == normalized
            }
            && let Some(output) = self.hls_outputs.get(&existing.storage_id)
            && output.device_id == device_id
        {
            output
                .last_access_unix
                .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
            return Ok(HlsSessionHandle {
                playlist_path: existing.playlist_path.clone(),
                exit_rx: existing.exit_tx.subscribe(),
                exit_failed: Arc::clone(&existing.exit_failed),
            });
        }

        let permit = self.begin_generation(&session_id, &device_id).await?;
        // Keep the request form (whose PlaySessionId belongs to the client)
        // for reuse comparison.  FFmpeg receives a separate opaque storage
        // id below, which must never make the next playlist refresh miss.
        let session_params = params.clone();

        // PlaySessionId is supplied by the client and is not a filesystem
        // identifier. Keep it for task tracking, but use an opaque local id
        // for every path passed to FFmpeg.
        let storage_id = Uuid::new_v4().simple().to_string();
        let output_dir = self.transcode_dir.join(&storage_id);
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|e| AppError::TranscodeError(format!("Cannot create transcode dir: {e}")))?;

        params.play_session_id = Some(storage_id.clone());
        let args = build_hls_args(&params, &output_dir);
        debug!("FFmpeg HLS args: {:?}", redacted_ffmpeg_args(&args));

        let mut command = media_command(&self.ffmpeg_path);
        command
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&output_dir).await;
                return Err(AppError::TranscodeError(format!(
                    "Failed to spawn FFmpeg HLS: {error}"
                )));
            }
        };

        // Stderr monitor
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_monitor(stderr, session_id.clone(), "HLS");
        }

        let is_remux_only = is_remux_only_params(&params);
        let generation = Uuid::new_v4();
        let _registration = self.lock_registry();
        self.hls_outputs.insert(
            storage_id.clone(),
            HlsOutputInfo {
                session_id: session_id.clone(),
                device_id: device_id.clone(),
                generation,
                item_id: item_id.clone(),
                user_id: user_id.clone(),
                request_meta: request_meta.clone(),
                is_remux_only,
                output_dir: output_dir.clone(),
                last_access_unix: Arc::new(AtomicI64::new(chrono::Utc::now().timestamp())),
                completed_at_unix: Arc::new(AtomicI64::new(0)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
            },
        );
        self.hls_reaper_notify.notify_one();

        let playlist = output_dir.join(format!("{storage_id}.m3u8"));
        let (exit_tx, exit_rx) = watch::channel(false);
        let exit_failed = Arc::new(AtomicBool::new(false));
        self.hls_sessions.insert(
            session_id.clone(),
            HlsSessionInfo {
                storage_id: storage_id.clone(),
                item_id: item_id.clone(),
                user_id,
                request_meta,
                params: session_params,
                fell_back_to_software,
                playlist_path: playlist.clone(),
                exit_tx: exit_tx.clone(),
                exit_failed: Arc::clone(&exit_failed),
            },
        );

        self.track_child(
            child,
            TranscodeTaskInfo {
                session_id: session_id.clone(),
                device_id,
                item_id,
                is_remux_only,
                generation,
            },
            Some(storage_id.clone()),
            Some(exit_tx),
            Some(Arc::clone(&exit_failed)),
            permit,
        );

        Ok(HlsSessionHandle {
            playlist_path: playlist,
            exit_rx,
            exit_failed,
        })
    }

    fn track_child(
        &self,
        mut child: Child,
        task: TranscodeTaskInfo,
        hls_storage_id: Option<String>,
        exit_tx: Option<watch::Sender<bool>>,
        exit_failed: Option<Arc<AtomicBool>>,
        permit: DynamicGatePermit,
    ) -> (watch::Sender<bool>, watch::Receiver<bool>) {
        let session_id = task.session_id.clone();
        let generation = task.generation;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (proc_exit_tx, proc_exit_rx) = watch::channel(false);

        if let Some(previous) = self.process_controls.insert(
            session_id.clone(),
            ProcessControl {
                generation,
                cancel_tx: cancel_tx.clone(),
                exit_rx: proc_exit_rx.clone(),
            },
        ) {
            let _ = previous.cancel_tx.send(true);
        }
        // Register before the monitor starts so an immediately exiting process
        // cannot leave behind a stale task entry.
        self.active_tasks.insert(session_id.clone(), task);

        let tasks = Arc::clone(&self.active_tasks);
        let controls = Arc::clone(&self.process_controls);
        let hls_outputs = Arc::clone(&self.hls_outputs);
        let hls_sessions = Arc::clone(&self.hls_sessions);
        tokio::spawn(async move {
            let mut was_cancelled = false;
            let status = tokio::select! {
                status = child.wait() => status,
                changed = cancel_rx.changed() => {
                    if changed.is_ok()
                        && *cancel_rx.borrow()
                    {
                        was_cancelled = true;
                        if let Err(error) = child.start_kill() {
                            warn!("FFmpeg [{session_id}] kill error: {error}");
                        }
                    }
                    child.wait().await
                }
            };
            // Release the concurrency permit once the OS child has exited and
            // BEFORE signalling `exit_tx` / `proc_exit_tx`, so a software
            // fallback triggered on unexpected exit can acquire a slot even
            // when `MaxConcurrentTranscodes == 1`.
            drop(permit);

            let completed_successfully = status.as_ref().is_ok_and(|status| status.success());
            let failed_unexpectedly = !was_cancelled && !completed_successfully;
            match status {
                Ok(status) if !status.success() => {
                    debug!("FFmpeg [{session_id}] exited with status: {status}");
                }
                Err(error) => {
                    error!("FFmpeg [{session_id}] wait error: {error}");
                }
                _ => {}
            }

            tasks.remove_if(&session_id, |_, task| task.generation == generation);
            controls.remove_if(&session_id, |_, control| control.generation == generation);

            if let Some(storage_id) = hls_storage_id {
                // Keep completed VOD sessions mapped in `hls_sessions` until
                // `stop_for_device` or the reaper removes them so playlist
                // refreshes near EOF still serve `#EXT-X-ENDLIST` instead of
                // restarting a new FFmpeg transcode from 00:00.
                if !completed_successfully {
                    hls_sessions
                        .remove_if(&session_id, |_, session| session.storage_id == storage_id);
                }
                if let Some(output) = hls_outputs.get(&storage_id) {
                    output
                        .completed_successfully
                        .store(completed_successfully, Ordering::Release);
                    output
                        .completed_at_unix
                        .store(chrono::Utc::now().timestamp(), Ordering::Release);
                }
            }
            if let Some(flag) = exit_failed {
                flag.store(failed_unexpectedly, Ordering::Release);
            }
            if let Some(exit_tx) = exit_tx {
                let _ = exit_tx.send(true);
            }
            let _ = proc_exit_tx.send(true);
        });
        (cancel_tx, proc_exit_rx)
    }

    /// Cancel a transcode session by session ID.
    pub fn cancel(&self, session_id: &str) -> bool {
        let Some(control) = self.process_controls.get(session_id) else {
            return false;
        };
        let _ = control.cancel_tx.send(true);
        true
    }

    /// Stop a transcode only when it belongs to the reporting device, then
    /// discard any HLS output owned by that play session. Playback reports are
    /// client-controlled input and must not be able to cancel another device.
    pub async fn stop_for_device(&self, session_id: &str, device_id: &str) -> bool {
        self.stop_matching(Some(session_id), Some(device_id)).await
    }

    fn stop_snapshot(
        &self,
        session_id: Option<&str>,
        device_id: Option<&str>,
    ) -> HashMap<String, StopTargets> {
        let _registration = self.lock_registry();
        let matches = |session: &str, device: &str| {
            session_id.is_none_or(|id| id == session) && device_id.is_none_or(|id| id == device)
        };
        let mut snapshot = HashMap::<String, StopTargets>::new();
        for task in self.active_tasks.iter() {
            if matches(task.key(), &task.device_id) {
                let targets = snapshot.entry(task.key().clone()).or_default();
                targets.active_generation = Some(task.generation);
            }
        }
        for output in self.hls_outputs.iter() {
            if matches(&output.session_id, &output.device_id) {
                let targets = snapshot.entry(output.session_id.clone()).or_default();
                targets.outputs.push(HlsOutputTarget {
                    storage_id: output.key().clone(),
                    output_dir: output.output_dir.clone(),
                    generation: output.generation,
                });
            }
        }
        snapshot
    }

    async fn stop_matching(&self, session_id: Option<&str>, device_id: Option<&str>) -> bool {
        // Capture every session before waiting for the first lock or child.
        // A replacement published during either wait belongs to a later start.
        let snapshot = self.stop_snapshot(session_id, device_id);
        let stopped = !snapshot.is_empty();
        for (id, targets) in snapshot {
            let session_lock = self.session_locks.lock_for(id.clone());
            let _gate = session_lock.lock().await;
            self.stop_locked(&id, targets).await;
        }
        stopped
    }

    async fn stop_locked(&self, session_id: &str, targets: StopTargets) {
        let exit_rx = self.process_controls.get(session_id).and_then(|control| {
            if Some(control.generation) != targets.active_generation {
                return None;
            }
            let _ = control.cancel_tx.send(true);
            Some(control.exit_rx.clone())
        });
        if let Some(mut rx) = exit_rx {
            let _ = tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|done| *done)).await;
        }
        for target in targets.outputs {
            let removed = self.hls_outputs.remove_if(&target.storage_id, |_, output| {
                output.generation == target.generation && output.output_dir == target.output_dir
            });
            let Some((_, output)) = removed else {
                continue;
            };
            self.hls_sessions.remove_if(session_id, |_, session| {
                session.storage_id == target.storage_id
            });
            remove_hls_dir(&output.output_dir).await;
        }
    }

    /// Cancel every active FFmpeg transcode, wait briefly for processes to exit
    /// (preventing orphaned children across `System/Restart` `exec()`), and
    /// clean up all tracked HLS temp directories.
    pub async fn shutdown_all(&self) {
        let mut exit_receivers = Vec::new();
        for entry in self.process_controls.iter() {
            let _ = entry.value().cancel_tx.send(true);
            exit_receivers.push(entry.value().exit_rx.clone());
        }
        if !exit_receivers.is_empty() {
            let wait_all = async {
                for mut rx in exit_receivers {
                    let _ = rx.wait_for(|done| *done).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(3), wait_all).await;
        }
        self.hls_sessions.clear();
        let dirs: Vec<(String, PathBuf)> = self
            .hls_outputs
            .iter()
            .map(|o| (o.key().clone(), o.output_dir.clone()))
            .collect();
        for (storage_id, dir) in dirs {
            self.hls_outputs.remove(&storage_id);
            remove_hls_dir(&dir).await;
        }
    }

    /// Returns `true` when `session_id` has an active transcode or tracked HLS
    /// output owned by a different device than `device_id`.
    pub fn session_owned_by_other_device(&self, session_id: &str, device_id: &str) -> bool {
        self.active_tasks
            .get(session_id)
            .is_some_and(|task| task.device_id != device_id)
            || self
                .hls_outputs
                .iter()
                .any(|output| output.session_id == session_id && output.device_id != device_id)
    }

    /// Cancel all active transcodes and remove tracked HLS sessions and output
    /// directories for a device.
    pub fn cancel_by_device(&self, device_id: &str) {
        let snapshot = self.stop_snapshot(None, Some(device_id));
        if snapshot.is_empty() {
            return;
        }
        let mut cleanup_work: Vec<(Option<watch::Receiver<bool>>, Vec<PathBuf>)> = Vec::new();
        for (session_id, targets) in snapshot {
            let mut exit_rx = None;
            if let Some(active_gen) = targets.active_generation
                && let Some(control) = self.process_controls.get(&session_id)
                && control.generation == active_gen
            {
                let _ = control.cancel_tx.send(true);
                exit_rx = Some(control.exit_rx.clone());
            }
            let mut dirs_to_remove = Vec::new();
            for target in targets.outputs {
                let removed = self.hls_outputs.remove_if(&target.storage_id, |_, output| {
                    output.generation == target.generation && output.output_dir == target.output_dir
                });
                if let Some((_, output)) = removed {
                    self.hls_sessions.remove_if(&session_id, |_, session| {
                        session.storage_id == target.storage_id
                    });
                    dirs_to_remove.push(output.output_dir);
                }
            }
            if !dirs_to_remove.is_empty() {
                cleanup_work.push((exit_rx, dirs_to_remove));
            }
        }
        if !cleanup_work.is_empty()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                for (exit_rx, dirs) in cleanup_work {
                    if let Some(mut rx) = exit_rx {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            rx.wait_for(|done| *done),
                        )
                        .await;
                    }
                    for dir in dirs {
                        remove_hls_dir(&dir).await;
                    }
                }
            });
        }
    }

    /// Cancel every active transcode and remove all tracked HLS output
    /// directories owned by `device_id`.
    pub async fn stop_all_for_device(&self, device_id: &str) {
        self.stop_matching(None, Some(device_id)).await;
    }

    /// Resolve a generated HLS segment while enforcing item ownership.
    pub async fn resolve_hls_segment(
        &self,
        item_id: &str,
        user_id: &str,
        segment_name: &str,
    ) -> AppResult<Option<PathBuf>> {
        let Some((storage_id, _)) = segment_name.split_once('_') else {
            return Ok(None);
        };
        if storage_id.len() != 32
            || !storage_id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || segment_name.contains(['/', '\\'])
        {
            return Ok(None);
        }

        let Some(output) = self.hls_outputs.get(storage_id) else {
            return Ok(None);
        };
        if output.item_id != item_id || output.user_id != user_id {
            return Ok(None);
        }
        output
            .last_access_unix
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let path = output.output_dir.join(segment_name);
        drop(output);

        match tokio::fs::try_exists(&path).await {
            Ok(true) => Ok(Some(path)),
            Ok(false) => Ok(None),
            Err(error) => Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect HLS segment {}: {error}", path.display()),
            ))),
        }
    }

    /// Resolve a generated HLS segment in memory using the opaque 32-hex
    /// `storage_id` prefix, verifying user ownership, requested item/source
    /// binding, and access epoch so steady-state segment fetches avoid PG.
    pub async fn resolve_hls_segment_for_request(
        &self,
        requested_item_id: &str,
        media_source_id: Option<&str>,
        user_id: &str,
        access_epoch: u64,
        segment_name: &str,
    ) -> AppResult<Option<PathBuf>> {
        let Some((storage_id, _)) = segment_name.split_once('_') else {
            return Ok(None);
        };
        if storage_id.len() != 32
            || !storage_id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || segment_name.contains(['/', '\\'])
        {
            return Ok(None);
        }

        let Some(output) = self.hls_outputs.get(storage_id) else {
            return Ok(None);
        };
        let item_matches = output.request_meta.requested_item_id == requested_item_id
            || output.item_id == requested_item_id;
        let source_matches = match media_source_id {
            Some(source) => output.request_meta.media_source_id.as_deref() == Some(source),
            None => true,
        };
        if output.user_id != user_id
            || output.request_meta.access_epoch != access_epoch
            || !item_matches
            || !source_matches
        {
            return Ok(None);
        }
        output
            .last_access_unix
            .store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let path = output.output_dir.join(segment_name);
        drop(output);

        match tokio::fs::try_exists(&path).await {
            Ok(true) => Ok(Some(path)),
            Ok(false) => Ok(None),
            Err(error) => Err(AppError::IoError(std::io::Error::new(
                error.kind(),
                format!("Cannot inspect HLS segment {}: {error}", path.display()),
            ))),
        }
    }

    /// Stop the session and clean up its HLS outputs in one operation. Used
    /// for administrator cancellation where there is no device restriction.
    pub async fn cleanup_hls(&self, session_id: &str) {
        self.stop_matching(Some(session_id), None).await;
    }

    /// Remove HLS directories left by a previous server process.
    pub async fn cleanup_orphaned_hls(&self) -> AppResult<usize> {
        let mut entries = match tokio::fs::read_dir(&self.transcode_dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => {
                return Err(AppError::IoError(std::io::Error::new(
                    error.kind(),
                    format!(
                        "Cannot read transcode directory {}: {error}",
                        self.transcode_dir.display()
                    ),
                )));
            }
        };

        let mut removed = 0usize;
        while let Some(entry) = entries.next_entry().await.map_err(|error| {
            AppError::IoError(std::io::Error::new(
                error.kind(),
                format!(
                    "Cannot enumerate transcode directory {}: {error}",
                    self.transcode_dir.display()
                ),
            ))
        })? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.len() != 32 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let file_type = entry.file_type().await.map_err(|error| {
                AppError::IoError(std::io::Error::new(
                    error.kind(),
                    format!(
                        "Cannot inspect transcode output {}: {error}",
                        entry.path().display()
                    ),
                ))
            })?;
            if file_type.is_dir() {
                remove_hls_dir(&entry.path()).await;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn redacted_ffmpeg_args(args: &[String]) -> Vec<String> {
    let mut redact_next_input = false;
    args.iter()
        .map(|arg| {
            if redact_next_input {
                redact_next_input = false;
                if arg.contains("://") {
                    return redact_media_url(arg);
                }
            }
            if arg == "-i" {
                redact_next_input = true;
            }
            arg.clone()
        })
        .collect()
}

fn spawn_stderr_monitor(stderr: ChildStderr, session_id: String, mode: &'static str) {
    tokio::spawn(async move {
        let mut stderr = stderr;
        let mut chunk = [0_u8; 8 * 1024];
        let mut tail = Vec::with_capacity(FFMPEG_STDERR_TAIL_LIMIT);
        let mut total_bytes = 0_u64;

        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    total_bytes = total_bytes.saturating_add(read as u64);
                    append_bounded_tail(&mut tail, &chunk[..read]);
                }
                Err(error) => {
                    debug!("FFmpeg {mode} [{session_id}] stderr read error: {error}");
                    break;
                }
            }
        }

        if !tail.is_empty() {
            let tail = String::from_utf8_lossy(&tail);
            let tail = redact_media_urls_in_text(&tail);
            debug!(
                stderr_bytes = total_bytes,
                "FFmpeg {mode} [{session_id}] stderr tail: {tail}"
            );
        }
    });
}

fn append_bounded_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= FFMPEG_STDERR_TAIL_LIMIT {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - FFMPEG_STDERR_TAIL_LIMIT..]);
        return;
    }
    let overflow = tail
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(FFMPEG_STDERR_TAIL_LIMIT);
    if overflow > 0 {
        tail.drain(..overflow);
    }
    tail.extend_from_slice(chunk);
}

fn transcode_capacity_error() -> AppError {
    AppError::PlainText {
        status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
        message: "Transcode capacity reached. Please try again shortly.".into(),
    }
}

async fn reap_hls_outputs(
    outputs: &DashMap<String, HlsOutputInfo>,
    sessions: &DashMap<String, HlsSessionInfo>,
    controls: &DashMap<String, ProcessControl>,
    now_unix: i64,
) {
    let abandoned: Vec<(String, String, Uuid)> = outputs
        .iter()
        .filter(|output| hls_output_is_abandoned(output.value(), now_unix))
        .map(|output| {
            (
                output.key().clone(),
                output.session_id.clone(),
                output.generation,
            )
        })
        .collect();
    for (storage_id, session_id, generation) in abandoned {
        // Recheck after collection: a segment request may have refreshed this
        // output, or the client may have replaced the same PlaySessionId.
        if !outputs.get(&storage_id).is_some_and(|output| {
            output.generation == generation && hls_output_is_abandoned(output.value(), now_unix)
        }) {
            continue;
        }
        sessions.remove_if(&session_id, |_, session| session.storage_id == storage_id);
        if let Some(control) = controls
            .get(&session_id)
            .filter(|control| control.generation == generation)
        {
            let _ = control.cancel_tx.send(true);
        }
        // Start the short failed-output retention even if the child is stuck
        // in the operating system and never reports its own exit status.
        if let Some(output) = outputs.get(&storage_id) {
            output
                .completed_at_unix
                .compare_exchange(0, now_unix, Ordering::AcqRel, Ordering::Acquire)
                .ok();
        }
        warn!(%session_id, %storage_id, "Cancelled abandoned HLS transcode");
    }

    let expired: Vec<String> = outputs
        .iter()
        .filter(|output| hls_output_is_expired(output.value(), now_unix))
        .map(|output| output.key().clone())
        .collect();
    for storage_id in expired {
        if let Some((_, output)) = outputs.remove_if(&storage_id, |_, output| {
            hls_output_is_expired(output, now_unix)
        }) {
            sessions.remove_if(&output.session_id, |_, session| {
                session.storage_id == storage_id
            });
            remove_hls_dir(&output.output_dir).await;
        }
    }
}

fn hls_output_is_abandoned(output: &HlsOutputInfo, now_unix: i64) -> bool {
    output.completed_at_unix.load(Ordering::Acquire) <= 0
        && now_unix.saturating_sub(output.last_access_unix.load(Ordering::Relaxed))
            >= ACTIVE_HLS_IDLE_TIMEOUT.as_secs() as i64
}

fn hls_output_is_expired(output: &HlsOutputInfo, now_unix: i64) -> bool {
    let completed_at = output.completed_at_unix.load(Ordering::Acquire);
    if completed_at <= 0 {
        return false;
    }
    let last_access = output.last_access_unix.load(Ordering::Relaxed);
    let retention = if output.completed_successfully.load(Ordering::Acquire) {
        HLS_IDLE_RETENTION
    } else {
        FAILED_HLS_IDLE_RETENTION
    };
    now_unix.saturating_sub(completed_at.max(last_access)) >= retention.as_secs() as i64
}

async fn remove_hls_dir(dir: &std::path::Path) {
    if let Err(error) = tokio::fs::remove_dir_all(dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!("Failed to clean up HLS dir {}: {error}", dir.display());
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::process::Command;

    fn test_task(session_id: &str) -> TranscodeTaskInfo {
        TranscodeTaskInfo {
            session_id: session_id.to_string(),
            device_id: "test-device".to_string(),
            item_id: "test-item".to_string(),
            generation: Uuid::new_v4(),
            is_remux_only: false,
        }
    }

    #[test]
    fn active_play_method_prefers_tasks_and_respects_explicit_sessions() {
        let manager = TranscodeManager::new("/unused/ffmpeg", PathBuf::new());
        let task = test_task("session");
        let output = HlsOutputInfo {
            session_id: task.session_id.clone(),
            device_id: task.device_id.clone(),
            generation: Uuid::new_v4(),
            item_id: task.item_id.clone(),
            user_id: "user".into(),
            request_meta: HlsRequestMetadata::default(),
            is_remux_only: true,
            output_dir: PathBuf::new(),
            last_access_unix: Arc::new(AtomicI64::new(0)),
            completed_at_unix: Arc::new(AtomicI64::new(0)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
        };
        manager.hls_outputs.insert("output".into(), output.clone());
        manager.active_tasks.insert("session".into(), task);
        let lookup = |session, device, item| manager.active_play_method(session, device, item);
        assert_eq!(lookup(None, "test-device", None), Some("Transcode"));
        assert_eq!(lookup(Some("session"), "", None), Some("Transcode"));
        assert_eq!(lookup(Some("missing"), "test-device", None), None);
        assert_eq!(lookup(None, " ", Some("test-item")), None);
        assert_eq!(lookup(Some("session"), "other", None), None);
        assert_eq!(lookup(None, "test-device", Some("other")), None);

        manager.active_tasks.remove("session");
        assert_eq!(lookup(Some(" session "), "", None), Some("DirectStream"));
        output.completed_at_unix.store(1, Ordering::Relaxed);
        assert_eq!(lookup(None, "test-device", None), None);
        output.completed_successfully.store(true, Ordering::Relaxed);
        assert_eq!(
            lookup(Some(" "), " test-device ", None),
            Some("DirectStream")
        );
    }

    async fn wait_until_inactive(manager: &TranscodeManager, session_id: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while manager.active_tasks.contains_key(session_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child process did not become inactive");
    }

    #[tokio::test]
    async fn direct_stream_start_waits_for_the_same_session_lock_as_hls() {
        let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
        let lock = manager.session_locks.lock_for("shared".into());
        let guard = lock.lock().await;
        let start = manager.start_stream(
            TranscodeParams::default(),
            "shared".into(),
            "device".into(),
            "item".into(),
        );
        tokio::pin!(start);
        tokio::select! {
            biased;
            _ = &mut start => panic!("started while the same session was locked"),
            _ = std::future::ready(()) => {}
        }
        drop(guard);
        // The deliberately missing executable is reached only after unlock.
        assert!(matches!(start.await, Err(AppError::TranscodeError(_))));
    }

    #[tokio::test]
    async fn cancel_terminates_the_tracked_child() {
        let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();

        manager.track_child(
            child,
            test_task("cancel-test"),
            None,
            None,
            None,
            manager.acquire_transcode_slot().unwrap(),
        );
        assert!(manager.cancel("cancel-test"));
        wait_until_inactive(&manager, "cancel-test").await;
        assert!(!manager.cancel("cancel-test"));
    }

    #[tokio::test]
    async fn immediately_exiting_child_does_not_leave_a_stale_task() {
        let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exit 0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        let (exit_tx, mut exit_rx) = watch::channel(false);

        manager.track_child(
            child,
            test_task("short-test"),
            None,
            Some(exit_tx),
            None,
            manager.acquire_transcode_slot().unwrap(),
        );
        assert!(exit_rx.wait_for(|exited| *exited).await.is_ok());
        wait_until_inactive(&manager, "short-test").await;
    }

    #[tokio::test]
    async fn hls_segments_are_scoped_to_their_item_and_output_directory() {
        let root = std::env::temp_dir().join(format!("linlang-hls-test-{}", Uuid::new_v4()));
        let storage_id = Uuid::new_v4().simple().to_string();
        let output_dir = root.join(&storage_id);
        tokio::fs::create_dir_all(&output_dir).await.unwrap();
        let segment_name = format!("{storage_id}_00000.ts");
        let segment_path = output_dir.join(&segment_name);
        tokio::fs::write(&segment_path, b"segment").await.unwrap();

        let manager = TranscodeManager::new("/unused/ffmpeg", &root);
        manager.hls_outputs.insert(
            storage_id.clone(),
            HlsOutputInfo {
                session_id: "session-a".into(),
                device_id: "device-a".into(),
                generation: Uuid::new_v4(),
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: HlsRequestMetadata {
                    requested_item_id: "parent-a".into(),
                    media_source_id: Some("mediasource_item-a".into()),
                    access_epoch: 7,
                    catalog_epoch: 3,
                },
                output_dir: output_dir.clone(),
                last_access_unix: Arc::new(AtomicI64::new(0)),
                completed_at_unix: Arc::new(AtomicI64::new(0)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
                is_remux_only: false,
            },
        );

        assert_eq!(
            manager
                .resolve_hls_segment("item-a", "user-a", &segment_name)
                .await
                .unwrap(),
            Some(segment_path.clone())
        );
        assert_eq!(
            manager
                .resolve_hls_segment_for_request(
                    "parent-a",
                    Some("mediasource_item-a"),
                    "user-a",
                    7,
                    &segment_name,
                )
                .await
                .unwrap(),
            Some(segment_path)
        );
        // Mismatched media source or advanced access epoch must miss the memory fast path.
        assert!(
            manager
                .resolve_hls_segment_for_request(
                    "parent-a",
                    Some("mediasource_other"),
                    "user-a",
                    7,
                    &segment_name,
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            manager
                .resolve_hls_segment_for_request(
                    "parent-a",
                    Some("mediasource_item-a"),
                    "user-a",
                    8,
                    &segment_name,
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            manager
                .resolve_hls_segment("item-b", "user-a", &segment_name)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            manager
                .resolve_hls_segment("item-a", "user-b", &segment_name)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            manager
                .resolve_hls_segment("item-a", "user-a", &format!("{storage_id}_../secret.ts"),)
                .await
                .unwrap()
                .is_none()
        );

        manager.cleanup_hls("session-a").await;
        assert!(!output_dir.exists());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn matching_hls_playlist_reuses_the_existing_process_output() {
        let root = std::env::temp_dir().join(format!("linlang-hls-reuse-{}", Uuid::new_v4()));
        let storage_id = Uuid::new_v4().simple().to_string();
        let output_dir = root.join(&storage_id);
        let playlist_path = output_dir.join(format!("{storage_id}.m3u8"));
        let params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            ..Default::default()
        };
        let manager = TranscodeManager::new("/definitely-not-started", &root);
        let request_meta = HlsRequestMetadata {
            requested_item_id: "item-a".into(),
            media_source_id: Some("mediasource_item-a".into()),
            access_epoch: 2,
            catalog_epoch: 5,
        };
        manager.hls_outputs.insert(
            storage_id.clone(),
            HlsOutputInfo {
                session_id: "session-a".into(),
                device_id: "device-a".into(),
                generation: Uuid::new_v4(),
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: request_meta.clone(),
                output_dir,
                last_access_unix: Arc::new(AtomicI64::new(0)),
                completed_at_unix: Arc::new(AtomicI64::new(0)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
                is_remux_only: false,
            },
        );
        let (exit_tx, _) = watch::channel(false);
        manager.hls_sessions.insert(
            "session-a".into(),
            HlsSessionInfo {
                storage_id,
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: request_meta.clone(),
                params: params.clone(),
                fell_back_to_software: false,
                playlist_path: playlist_path.clone(),
                exit_tx,
                exit_failed: Arc::new(AtomicBool::new(false)),
            },
        );

        // Memory-only reuse matches even without DB-derived input/source_video_codec.
        let candidate = TranscodeParams {
            input: String::new(),
            video_codec: Some("h264".into()),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            ..Default::default()
        };
        assert_eq!(
            manager
                .try_reuse_hls_session("session-a", "device-a", "user-a", &request_meta, &candidate)
                .unwrap()
                .playlist_path,
            playlist_path
        );
        // Any epoch change or bitrate change must miss memory reuse.
        let mut stale_meta = request_meta.clone();
        stale_meta.access_epoch += 1;
        assert!(
            manager
                .try_reuse_hls_session("session-a", "device-a", "user-a", &stale_meta, &candidate)
                .is_none()
        );
        let mut changed_params = candidate.clone();
        changed_params.video_bitrate = Some(2000);
        assert!(
            manager
                .try_reuse_hls_session(
                    "session-a",
                    "device-a",
                    "user-a",
                    &request_meta,
                    &changed_params,
                )
                .is_none()
        );

        assert_eq!(
            manager
                .start_hls(
                    params,
                    "session-a".into(),
                    "device-a".into(),
                    "item-a".into(),
                    "user-a".into(),
                    request_meta,
                )
                .await
                .unwrap()
                .playlist_path,
            playlist_path
        );
        assert_eq!(manager.session_locks.active_count(), 0);
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn ffmpeg_diagnostics_are_bounded_and_input_queries_are_redacted() {
        let mut tail = vec![b'a'; FFMPEG_STDERR_TAIL_LIMIT - 2];
        append_bounded_tail(&mut tail, b"bcdef");
        assert_eq!(tail.len(), FFMPEG_STDERR_TAIL_LIMIT);
        assert!(tail.ends_with(b"bcdef"));

        let args = vec![
            "-i".into(),
            "https://cdn.example.com/movie.mkv?token=secret".into(),
            "-f".into(),
            "hls".into(),
        ];
        let redacted = redacted_ffmpeg_args(&args);
        assert_eq!(redacted[1], "https://cdn.example.com/movie.mkv?***");
        assert!(!redacted.join(" ").contains("secret"));
    }

    #[tokio::test]
    async fn one_reaper_removes_completed_failed_outputs() {
        let root = std::env::temp_dir().join(format!("linlang-hls-reaper-{}", Uuid::new_v4()));
        let output_dir = root.join("output");
        tokio::fs::create_dir_all(&output_dir).await.unwrap();
        let outputs = DashMap::new();
        outputs.insert(
            "failed".into(),
            HlsOutputInfo {
                session_id: "session-a".into(),
                device_id: "device-a".into(),
                generation: Uuid::new_v4(),
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: HlsRequestMetadata::default(),
                output_dir: output_dir.clone(),
                last_access_unix: Arc::new(AtomicI64::new(1)),
                completed_at_unix: Arc::new(AtomicI64::new(1)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
                is_remux_only: false,
            },
        );

        reap_hls_outputs(
            &outputs,
            &DashMap::new(),
            &DashMap::new(),
            FAILED_HLS_IDLE_RETENTION.as_secs() as i64 + 1,
        )
        .await;

        assert!(outputs.is_empty());
        assert!(!output_dir.exists());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn reaper_cancels_active_hls_after_segment_inactivity() {
        let root = std::env::temp_dir().join(format!("linlang-hls-idle-{}", Uuid::new_v4()));
        let storage_id = Uuid::new_v4().simple().to_string();
        let output_dir = root.join(&storage_id);
        tokio::fs::create_dir_all(&output_dir).await.unwrap();
        let outputs = DashMap::new();
        let generation = Uuid::new_v4();
        outputs.insert(
            storage_id.clone(),
            HlsOutputInfo {
                session_id: "idle-session".into(),
                device_id: "device-a".into(),
                generation,
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: HlsRequestMetadata::default(),
                output_dir,
                last_access_unix: Arc::new(AtomicI64::new(1)),
                completed_at_unix: Arc::new(AtomicI64::new(0)),
                completed_successfully: Arc::new(AtomicBool::new(false)),
                is_remux_only: false,
            },
        );
        let sessions = DashMap::new();
        let (exit_tx, _) = watch::channel(false);
        sessions.insert(
            "idle-session".into(),
            HlsSessionInfo {
                storage_id: storage_id.clone(),
                item_id: "item-a".into(),
                user_id: "user-a".into(),
                request_meta: HlsRequestMetadata::default(),
                params: TranscodeParams::default(),
                fell_back_to_software: false,
                playlist_path: root.join("playlist.m3u8"),
                exit_tx,
                exit_failed: Arc::new(AtomicBool::new(false)),
            },
        );
        let controls = DashMap::new();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (_exit_tx, exit_rx) = watch::channel(true);
        controls.insert(
            "idle-session".into(),
            ProcessControl {
                generation,
                cancel_tx,
                exit_rx,
            },
        );

        reap_hls_outputs(
            &outputs,
            &sessions,
            &controls,
            ACTIVE_HLS_IDLE_TIMEOUT.as_secs() as i64 + 1,
        )
        .await;

        assert!(*cancel_rx.borrow());
        assert!(!sessions.contains_key("idle-session"));
        assert!(
            outputs
                .get(&storage_id)
                .unwrap()
                .completed_at_unix
                .load(Ordering::Acquire)
                > 0
        );
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    async fn completed_hls_output(
        manager: &TranscodeManager,
        session: &str,
        device: &str,
    ) -> (String, HlsOutputInfo) {
        // A successful short-lived child leaves the VOD registration available
        // for reuse. The manager creates the output directory itself.
        let mut hls = manager
            .start_hls(
                TranscodeParams::default(),
                session.into(),
                device.into(),
                "item".into(),
                "user".into(),
                HlsRequestMetadata::default(),
            )
            .await
            .unwrap();
        assert!(hls.exit_rx.wait_for(|exited| *exited).await.is_ok());
        let dir = hls.playlist_path.parent().unwrap();
        assert!(tokio::fs::try_exists(dir).await.unwrap());
        let storage_id = manager
            .hls_sessions
            .get(session)
            .unwrap()
            .storage_id
            .clone();
        let completed = manager
            .hls_outputs
            .get(&storage_id)
            .unwrap()
            .value()
            .clone();
        assert!(completed.completed_successfully.load(Ordering::Acquire));
        (storage_id, completed)
    }

    #[tokio::test]
    async fn direct_stream_retires_completed_hls_before_device_stop() {
        let root = std::env::temp_dir().join(format!("linlang-hls-direct-{}", Uuid::new_v4()));
        let manager = TranscodeManager::with_max_concurrent("/bin/true", &root, 1);
        let session = "shared-session";
        let device = "test-device";
        let (storage_id, completed) = completed_hls_output(&manager, session, device).await;
        let _body = manager
            .start_stream(
                TranscodeParams::default(),
                session.into(),
                device.into(),
                "item".into(),
            )
            .await
            .unwrap();
        let direct = manager.active_tasks.get(session).unwrap().generation;
        assert_ne!(direct, completed.generation);
        assert!(!manager.hls_sessions.contains_key(session));
        assert!(!manager.hls_outputs.contains_key(&storage_id));
        assert!(manager.stop_for_device(session, device).await);
        assert!(!tokio::fs::try_exists(&completed.output_dir).await.unwrap());
        assert_eq!(
            manager.active_play_method(Some(session), device, None),
            None
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_one_generation_preserves_replacement_output_and_playlist() {
        let task = test_task("shared-session");
        let generation = task.generation;
        assert_stop_preserves_replacement(task, generation).await;
    }

    #[tokio::test]
    async fn stopping_direct_stream_retires_older_hls_and_preserves_newer_generation() {
        let direct = test_task("shared-session");
        assert_stop_preserves_replacement(direct, Uuid::new_v4()).await;
    }

    async fn assert_stop_preserves_replacement(task: TranscodeTaskInfo, hls_generation: Uuid) {
        let root = std::env::temp_dir().join(format!("linlang-hls-stop-{}", Uuid::new_v4()));
        let manager = TranscodeManager::new("/unused/ffmpeg", &root);
        let session_id = task.session_id.clone();
        let session = session_id.as_str();
        let generation = task.generation;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (exit_tx, exit_rx) = watch::channel(false);
        manager.process_controls.insert(
            session.into(),
            ProcessControl {
                generation,
                cancel_tx,
                exit_rx,
            },
        );
        manager.active_tasks.insert(session.into(), task);
        let output = |id: &str, generation| HlsOutputInfo {
            session_id: session.into(),
            device_id: "test-device".into(),
            generation,
            item_id: "test-item".into(),
            user_id: "test-user".into(),
            request_meta: HlsRequestMetadata::default(),
            is_remux_only: false,
            output_dir: root.join(id),
            last_access_unix: Arc::new(AtomicI64::new(1)),
            completed_at_unix: Arc::new(AtomicI64::new(0)),
            completed_successfully: Arc::new(AtomicBool::new(false)),
        };
        tokio::fs::create_dir_all(root.join("old")).await.unwrap();
        tokio::fs::create_dir_all(root.join("new")).await.unwrap();
        let old = output("old", hls_generation);
        if hls_generation != generation {
            // Completed HLS gen 1 retained alongside direct stream gen 2.
            old.completed_successfully.store(true, Ordering::Release);
            old.completed_at_unix.store(1, Ordering::Release);
        }
        manager.hls_outputs.insert("old".into(), old);

        // Publish gen 3 after the snapshot, while Stop waits for gen 2.
        let replace = async {
            cancel_rx.changed().await.unwrap();
            manager
                .hls_outputs
                .insert("new".into(), output("new", Uuid::new_v4()));
            manager.hls_sessions.insert(
                session.into(),
                HlsSessionInfo {
                    storage_id: "new".into(),
                    item_id: "test-item".into(),
                    user_id: "test-user".into(),
                    request_meta: HlsRequestMetadata::default(),
                    params: TranscodeParams::default(),
                    fell_back_to_software: false,
                    playlist_path: root.join("new/playlist.m3u8"),
                    exit_tx: watch::channel(false).0,
                    exit_failed: Arc::new(AtomicBool::new(false)),
                },
            );
            exit_tx.send(true).unwrap();
        };
        let (stopped, ()) = tokio::join!(manager.stop_for_device(session, "test-device"), replace);
        assert!(stopped);
        assert!(!manager.hls_outputs.contains_key("old"));
        assert!(!tokio::fs::try_exists(root.join("old")).await.unwrap());
        assert!(manager.hls_outputs.contains_key("new"));
        assert!(tokio::fs::try_exists(root.join("new")).await.unwrap());
        assert_eq!(manager.hls_sessions.get(session).unwrap().storage_id, "new");
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn device_stop_preserves_a_replaced_registration_while_waiting_for_the_lock() {
        let root = std::env::temp_dir().join(format!("linlang-hls-lock-{}", Uuid::new_v4()));
        let manager = TranscodeManager::new("/bin/true", &root);
        let session = "shared-session";
        let (storage_id, completed) = completed_hls_output(&manager, session, "device").await;
        let lock = manager.session_locks.lock_for(session.into());
        let guard = lock.lock().await;
        let stop = manager.stop_all_for_device("device");
        tokio::pin!(stop);
        tokio::select! {
            biased;
            _ = &mut stop => panic!("Stop skipped the locked session"),
            _ = std::future::ready(()) => {}
        }
        // Even if the storage path itself is reused, the captured generation
        // has gone away and its replacement must remain available.
        let replacement = Uuid::new_v4();
        manager.hls_outputs.get_mut(&storage_id).unwrap().generation = replacement;
        drop(guard);
        stop.await;
        assert_eq!(
            manager.hls_outputs.get(&storage_id).unwrap().generation,
            replacement
        );
        assert_eq!(
            manager.hls_sessions.get(session).unwrap().storage_id,
            storage_id
        );
        assert!(tokio::fs::try_exists(&completed.output_dir).await.unwrap());
        manager.stop_all_for_device("device").await;
        assert!(manager.hls_outputs.is_empty());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn stop_for_device_does_not_cancel_another_device() {
        let manager = TranscodeManager::new("/unused/ffmpeg", std::env::temp_dir());
        let mut task = test_task("owned-session");
        task.device_id = "device-a".into();
        let generation = task.generation;
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (_exit_tx, exit_rx) = watch::channel(true);
        manager.active_tasks.insert("owned-session".into(), task);
        manager.process_controls.insert(
            "owned-session".into(),
            ProcessControl {
                generation,
                cancel_tx,
                exit_rx,
            },
        );

        assert!(!manager.stop_for_device("owned-session", "device-b").await);
        assert!(!*cancel_rx.borrow());
        assert!(manager.stop_for_device("owned-session", "device-a").await);
        assert!(*cancel_rx.borrow());
    }

    #[test]
    fn dropping_direct_stream_signals_process_cancellation() {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let stream = CancelOnDropStream {
            inner: futures_util::stream::empty::<()>(),
            cancel_tx,
        };

        drop(stream);

        assert!(*cancel_rx.borrow());
    }

    #[test]
    fn transcode_capacity_rejects_excess_work_without_queueing() {
        let manager = TranscodeManager::with_max_concurrent("/unused/ffmpeg", "/tmp", 1);
        let permit = manager.acquire_transcode_slot().unwrap();
        assert!(manager.acquire_transcode_slot().is_err());
        drop(permit);
        assert!(manager.acquire_transcode_slot().is_ok());
    }

    #[tokio::test]
    async fn transcode_capacity_hot_reloads_both_up_and_down() {
        let manager = TranscodeManager::with_max_concurrent("/unused/ffmpeg", "/tmp", 1);
        let p1 = manager.acquire_transcode_slot().unwrap();
        assert!(manager.acquire_transcode_slot().is_err());

        // Raising the limit takes effect immediately.
        manager.set_max_concurrent(3);
        assert_eq!(manager.max_concurrent(), 3);
        let p2 = manager.acquire_transcode_slot().unwrap();
        let p3 = manager.acquire_transcode_slot().unwrap();
        assert!(manager.acquire_transcode_slot().is_err());

        // Lowering below currently active count keeps running slots intact
        // while blocking new work until active drops below the new limit.
        manager.set_max_concurrent(1);
        assert_eq!(manager.max_concurrent(), 1);
        drop(p3);
        assert!(manager.acquire_transcode_slot().is_err());
        drop(p2);
        assert!(manager.acquire_transcode_slot().is_err());
        drop(p1);
        assert!(manager.acquire_transcode_slot().is_ok());
    }

    #[tokio::test]
    async fn stop_all_for_device_and_ownership_checks_cover_completed_hls_outputs() {
        let root = std::env::temp_dir().join(format!("linlang-hls-devstop-{}", Uuid::new_v4()));
        let dir_a = root.join("aaaa");
        let dir_b = root.join("bbbb");
        tokio::fs::create_dir_all(&dir_a).await.unwrap();
        tokio::fs::create_dir_all(&dir_b).await.unwrap();

        let manager = TranscodeManager::new("/unused/ffmpeg", &root);
        manager.hls_outputs.insert(
            "aaaa".into(),
            HlsOutputInfo {
                session_id: "ps-a".into(),
                device_id: "device-a".into(),
                generation: Uuid::new_v4(),
                item_id: "item-1".into(),
                user_id: "user-1".into(),
                request_meta: HlsRequestMetadata::default(),
                output_dir: dir_a.clone(),
                last_access_unix: Arc::new(AtomicI64::new(0)),
                completed_at_unix: Arc::new(AtomicI64::new(1)),
                completed_successfully: Arc::new(AtomicBool::new(true)),
                is_remux_only: false,
            },
        );
        manager.hls_outputs.insert(
            "bbbb".into(),
            HlsOutputInfo {
                session_id: "ps-b".into(),
                device_id: "device-b".into(),
                generation: Uuid::new_v4(),
                item_id: "item-2".into(),
                user_id: "user-2".into(),
                request_meta: HlsRequestMetadata::default(),
                output_dir: dir_b.clone(),
                last_access_unix: Arc::new(AtomicI64::new(0)),
                completed_at_unix: Arc::new(AtomicI64::new(1)),
                completed_successfully: Arc::new(AtomicBool::new(true)),
                is_remux_only: false,
            },
        );

        assert!(manager.session_owned_by_other_device("ps-a", "device-b"));
        assert!(!manager.session_owned_by_other_device("ps-a", "device-a"));

        manager.stop_all_for_device("device-a").await;
        assert!(!dir_a.exists(), "device-a HLS directory must be cleaned up");
        assert!(dir_b.exists(), "device-b HLS directory must stay intact");

        // Also verify synchronous `cancel_by_device` waits for the cancelled
        // process to exit before removing its HLS temp directory.
        let generation_b = manager.hls_outputs.get("bbbb").unwrap().generation;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (proc_exit_tx, proc_exit_rx) = watch::channel(false);
        manager.active_tasks.insert(
            "ps-b".into(),
            TranscodeTaskInfo {
                session_id: "ps-b".into(),
                device_id: "device-b".into(),
                item_id: "item-2".into(),
                is_remux_only: false,
                generation: generation_b,
            },
        );
        manager.process_controls.insert(
            "ps-b".into(),
            ProcessControl {
                generation: generation_b,
                cancel_tx,
                exit_rx: proc_exit_rx,
            },
        );
        let (exit_tx, _) = watch::channel(false);
        manager.hls_sessions.insert(
            "ps-b".into(),
            HlsSessionInfo {
                storage_id: "bbbb".into(),
                item_id: "item-2".into(),
                user_id: "user-2".into(),
                request_meta: HlsRequestMetadata::default(),
                params: TranscodeParams::default(),
                fell_back_to_software: false,
                playlist_path: dir_b.join("bbbb.m3u8"),
                exit_tx,
                exit_failed: Arc::new(AtomicBool::new(false)),
            },
        );
        manager.cancel_by_device("device-b");
        assert!(*cancel_rx.borrow_and_update());
        assert!(!manager.hls_sessions.contains_key("ps-b"));
        assert!(!manager.hls_outputs.contains_key("bbbb"));
        // Directory remains present until the process signals exit, preventing
        // late segment flushes from recreating files after `remove_dir_all`.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(dir_b.exists());
        tokio::fs::write(dir_b.join("late_flush.ts"), b"tail")
            .await
            .unwrap();
        let _ = proc_exit_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), async {
            while dir_b.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancel_by_device should remove device-b HLS directory after exit");

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn software_fallback_hls_session_reuses_under_global_hw_accel_and_distinguishes_cancel() {
        let root = std::env::temp_dir().join(format!("linlang-hw-fb-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&root).await.unwrap();
        let manager = TranscodeManager::new("/bin/true", &root);
        let request_meta = HlsRequestMetadata {
            requested_item_id: "10".into(),
            media_source_id: None,
            access_epoch: 1,
            catalog_epoch: 1,
        };
        let hw_params = TranscodeParams {
            input: "/media/movie.mkv".into(),
            video_codec: Some("h264".into()),
            audio_codec: Some("aac".into()),
            container: "hls".into(),
            hls_segment_duration: Some(3),
            hw_accel: Some(crate::hardware::HardwareAcceleration::Vaapi),
            ..Default::default()
        };
        let mut handle = manager
            .start_hls_software_fallback(
                hw_params.clone(),
                "ps-fb".into(),
                "dev-1".into(),
                "10".into(),
                "user-1".into(),
                request_meta.clone(),
            )
            .await
            .unwrap();
        assert!(handle.exit_rx.wait_for(|done| *done).await.is_ok());
        assert!(!handle.exit_failed.load(Ordering::Acquire));

        // Subsequent playlist refresh still requests global HW accel, yet reuses
        // the active software fallback session instead of restarting failing HW.
        let reused = manager
            .try_reuse_hls_session("ps-fb", "dev-1", "user-1", &request_meta, &hw_params)
            .expect("software fallback session must reuse when global HW accel stays enabled");
        assert_eq!(reused.playlist_path, handle.playlist_path);

        // A cancelled child must NOT set `exit_failed` (only unexpected non-zero exits do).
        let cancel_manager = TranscodeManager::new("/bin/sleep", &root);
        let mut stream = cancel_manager
            .start_stream(
                TranscodeParams::default(),
                "ps-cancel".into(),
                "dev-1".into(),
                "10".into(),
            )
            .await
            .unwrap();
        assert!(cancel_manager.cancel("ps-cancel"));
        assert!(
            !stream
                .wait_for_unexpected_failure(Duration::from_secs(2))
                .await,
            "explicitly cancelled FFmpeg process must not trigger software fallback"
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }
}
