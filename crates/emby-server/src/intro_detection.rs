use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use butu_markers::{
    CmdOutput, EpisodeInput, MarkerType as DetectedMarkerType, MediaKind, MediaRunner, NullSink,
    SeasonInput, ShowInput, analyze_fast,
};
use emby_core::concurrency::{DynamicGate, RemoteStrmThrottle, until_cancelled};
use emby_core::state::AppState;
use emby_db::repo::{items, libraries, tasks};
use emby_media::process::media_command;
use rusty_chromaprint::{Configuration, Fingerprinter};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::mount_guard::library_option_bool;
use crate::workers::broadcast_library_changed;

const TICKS_PER_MILLISECOND: i64 = 10_000;
const MAX_MEDIA_COMMAND_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_FINGERPRINT_PCM_BYTES: usize = 64 * 1024 * 1024;

struct CancellationMonitor(Option<tokio::task::JoinHandle<()>>);

impl CancellationMonitor {
    fn new(
        mut rx: watch::Receiver<bool>,
        already_cancelled: bool,
        cancelled: &Arc<AtomicBool>,
        cancel_tx: &watch::Sender<bool>,
    ) -> Self {
        let cancelled = Arc::clone(cancelled);
        let cancel_tx = cancel_tx.clone();
        let forward = move || {
            cancelled.store(true, Ordering::Relaxed);
            let _ = cancel_tx.send(true);
        };
        if already_cancelled {
            forward();
            return Self(None);
        }
        Self(Some(tokio::spawn(async move {
            if rx.wait_for(|is_cancelled| *is_cancelled).await.is_ok() {
                forward();
            }
        })))
    }
}

impl Drop for CancellationMonitor {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// Detect recurring audio openings and credits across each eligible TV season.
/// This runs entirely locally: FFmpeg decodes audio and Rust Chromaprint creates
/// the fingerprints, so no external marker service receives library paths.
pub async fn detect_intro_markers_for_task(
    state: &AppState,
    library_scope: Option<i64>,
    task_key: Option<&str>,
) -> Result<()> {
    detect_intro_markers_scoped(state, library_scope, None, None, task_key).await
}

#[expect(
    clippy::cognitive_complexity,
    reason = "subproject-3: split episode selection and intro detection"
)]
pub async fn detect_intro_markers_scoped(
    state: &AppState,
    library_scope: Option<i64>,
    series_scope: Option<&HashSet<i64>>,
    external_cancel_rx: Option<watch::Receiver<bool>>,
    task_key: Option<&str>,
) -> Result<()> {
    if series_scope.is_some_and(HashSet::is_empty) {
        return Ok(());
    }
    if external_cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Ok(());
    }
    let _run_permit = state
        .intro_detection_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("intro detection worker is unavailable"))?;
    let enabled_libraries = libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter(|library| !library.is_virtual())
        .filter(|library| library.r#type.eq_ignore_ascii_case("tvshows"))
        .filter(|library| library_option_bool(&library.options, "EnableMarkerDetection", false))
        .filter(|library| library_scope.is_none_or(|id| id == library.id))
        .collect::<Vec<_>>();
    if enabled_libraries.is_empty() {
        return Ok(());
    }
    let (fingerprint_concurrency, allow_remote_strm, remote_strm_interval_ms) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.marker_detection_concurrency.clamp(1, 4),
            rt.enhancements.extract_remote_strm_media_info,
            rt.enhancements.remote_strm_probe_interval_ms,
        )
    };
    let enabled_library_ids: Vec<i64> =
        enabled_libraries.iter().map(|library| library.id).collect();
    let mut series = items::list_marker_series(&state.db, &enabled_library_ids).await?;
    if let Some(scope) = series_scope {
        series.retain(|row| scope.contains(&row.id));
    }
    if series.is_empty() {
        if let Some(key) = task_key {
            let _ = tasks::set_progress_by_key(&state.db, key, 100.0).await;
        }
        return Ok(());
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let _external_cancel_monitor = if let Some(rx) = external_cancel_rx {
        let already_cancelled = *rx.borrow();
        CancellationMonitor::new(rx, already_cancelled, &cancelled, &cancel_tx)
    } else {
        CancellationMonitor(None)
    };
    let mut _task_cancel_guard = None;
    let _cancellation_monitor = if let Some(task_key) = task_key {
        let (task_rx, guard) = state.register_task_cancellation(task_key);
        _task_cancel_guard = Some(guard);
        // Perform one DB check after registering the watch channel so a cancel
        // request that arrived before registration is still observed.
        let already_cancelled = tasks_is_cancelling(&state.db, task_key).await;
        CancellationMonitor::new(task_rx, already_cancelled, &cancelled, &cancel_tx)
    } else {
        CancellationMonitor(None)
    };
    let runner: Arc<dyn MediaRunner> = Arc::new(LinlangMediaRunner {
        ffmpeg_path: state.config.ffmpeg_path.clone(),
        io_semaphore: Arc::clone(&state.io_semaphore),
        background_cpu_budget: Arc::clone(&state.background_cpu_budget),
        analysis_gate: Arc::clone(&state.analysis_gate),
        remote_strm_throttle: Arc::clone(&state.remote_strm_throttle),
        remote_strm_interval_ms,
        cancel_rx,
    });

    let total_series = series.len();
    for (series_index, series) in series.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let episodes = items::list_marker_episodes(&state.db, series.id).await?;
        let mut seasons = BTreeMap::<i32, Vec<(EpisodeInput, bool)>>::new();
        for episode in episodes {
            let Some(stream_url) = episode
                .strm_target
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or(episode.path)
            else {
                continue;
            };
            if !allow_remote_strm
                && emby_media::strm::MediaSource::from_resolved_strm_target(stream_url.clone())
                    .is_remote()
            {
                continue;
            }
            let Some(duration_ms) = episode
                .run_time_ticks
                .filter(|ticks| *ticks > 0)
                .and_then(|ticks| u64::try_from(ticks / TICKS_PER_MILLISECOND).ok())
                .filter(|duration| *duration > 0)
            else {
                continue;
            };
            let has_markers =
                episode.intro_end_ticks.is_some() || episode.credits_start_ticks.is_some();
            let season = episode.parent_index_number.unwrap_or(0);
            seasons.entry(season).or_default().push((
                EpisodeInput {
                    id: episode.id.to_string(),
                    stream_url,
                    duration_ms,
                    season,
                    episode: episode.index_number.unwrap_or(0),
                    headers: None,
                },
                has_markers,
            ));
        }
        // Skip seasons with fewer than 2 episodes (cross-episode audio matching
        // requires at least 2) or where every eligible episode already has
        // detected markers, avoiding redundant FFmpeg re-decoding on every sweep.
        let pending_seasons: Vec<SeasonInput> = seasons
            .into_iter()
            .filter(|(_, eps)| eps.len() >= 2 && eps.iter().any(|(_, has)| !*has))
            .map(|(season_number, eps)| SeasonInput {
                season_number,
                episodes: eps.into_iter().map(|(ep, _)| ep).collect(),
            })
            .collect();
        if !pending_seasons.is_empty() {
            let show = ShowInput {
                title: series.name,
                external_ids: external_ids(&series.provider_ids, series.id),
                kind: MediaKind::Tv,
                seasons: pending_seasons,
            };
            let results = analyze_fast(
                Arc::clone(&runner),
                Arc::new(NullSink),
                vec![show],
                Arc::clone(&cancelled),
                fingerprint_concurrency,
            )
            .await
            .map_err(|error| anyhow!("audio fingerprint pipeline: {error}"))?;

            let mut updated = Vec::new();
            for result in results {
                let Ok(item_id) = result.episode_id.parse::<i64>() else {
                    continue;
                };
                if persist_markers(&state.db, item_id, &result.markers).await? {
                    updated.push(item_id.to_string());
                }
            }
            if !updated.is_empty() {
                state.invalidate_media_read_cache().await;
                for chunk in updated.chunks(1_000) {
                    broadcast_library_changed(state, &[], &[], chunk, &[]);
                }
                info!(
                    count = updated.len(),
                    "Persisted detected intro/outro markers"
                );
            }
        }
        if let Some(key) = task_key {
            let progress = (((series_index + 1) as f32) * 100.0 / total_series as f32).min(100.0);
            if let Err(error) = tasks::set_progress_by_key(&state.db, key, progress).await {
                warn!(task_key = key, %error, "Failed to update intro marker task progress");
            }
        }
    }
    if !cancelled.load(Ordering::Relaxed)
        && let Some(key) = task_key
        && let Err(error) = tasks::set_progress_by_key(&state.db, key, 100.0).await
    {
        warn!(task_key = key, %error, "Failed to finalize intro marker task progress");
    }
    Ok(())
}

pub(crate) async fn tasks_is_cancelling(pool: &emby_db::PgPool, task_key: &str) -> bool {
    match emby_db::repo::tasks::is_cancelling(pool, task_key).await {
        Ok(cancelling) => cancelling,
        Err(error) => {
            warn!(
                task_key,
                %error,
                "Failed to check scheduled task cancellation state"
            );
            false
        }
    }
}

fn external_ids(provider_ids: &Value, series_id: i64) -> Vec<String> {
    let mut ids: Vec<String> = provider_ids
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(provider, value)| {
            let prefix = match provider.to_ascii_lowercase().as_str() {
                "tmdb" => "tmdb",
                "tvdb" => "tvdb",
                "imdb" => "imdb",
                _ => return None,
            };
            value
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| format!("{prefix}://{id}"))
        })
        .collect();
    if ids.is_empty() {
        // butu uses this only to label the result. Linlang never sends it to a
        // provider and stores the markers against the episode UUID instead.
        ids.push(format!("tmdb://linlang-{series_id}"));
    }
    ids
}

async fn persist_markers(
    pool: &emby_db::PgPool,
    item_id: i64,
    markers: &[butu_markers::DetectedMarker],
) -> Result<bool> {
    let intro = markers
        .iter()
        .find(|marker| marker.marker_type == DetectedMarkerType::Intro)
        .map(|marker| (ms_to_ticks(marker.start_ms), ms_to_ticks(marker.end_ms)))
        .filter(|(start, end)| end > start);
    let credits = markers
        .iter()
        .find(|marker| marker.marker_type == DetectedMarkerType::Credits)
        .map(|marker| ms_to_ticks(marker.start_ms));
    if intro.is_none() && credits.is_none() {
        return Ok(false);
    }

    Ok(items::merge_intro_markers(pool, item_id, intro, credits).await?)
}

fn ms_to_ticks(ms: u64) -> i64 {
    ms.saturating_mul(TICKS_PER_MILLISECOND as u64)
        .min(i64::MAX as u64) as i64
}

struct LinlangMediaRunner {
    ffmpeg_path: PathBuf,
    io_semaphore: Arc<tokio::sync::Semaphore>,
    background_cpu_budget: Arc<tokio::sync::Semaphore>,
    analysis_gate: Arc<DynamicGate>,
    remote_strm_throttle: Arc<RemoteStrmThrottle>,
    remote_strm_interval_ms: u64,
    cancel_rx: watch::Receiver<bool>,
}

fn ffmpeg_args_have_remote_input(args: &[String]) -> bool {
    args.windows(2).any(|pair| {
        pair[0] == "-i"
            && emby_media::strm::MediaSource::from_resolved_strm_target(pair[1].clone()).is_remote()
    })
}

#[async_trait]
impl MediaRunner for LinlangMediaRunner {
    async fn ffmpeg(&self, args: &[String]) -> std::result::Result<CmdOutput, String> {
        let mut cancel_rx = self.cancel_rx.clone();
        if *cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        // Acquire analysis_gate BEFORE io_semaphore to match video_previews.rs
        // and avoid idling foreground I/O permits while queued behind analysis.
        let _analysis_permit = self.analysis_gate.acquire().await;
        if *cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let _permit = self
            .io_semaphore
            .acquire()
            .await
            .map_err(|_| "media I/O limiter is unavailable".to_string())?;
        if *cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let is_remote = ffmpeg_args_have_remote_input(args);
        if is_remote {
            self.remote_strm_throttle
                .pace(self.remote_strm_interval_ms)
                .await;
        }
        if *cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let Some(cpu_permit) =
            until_cancelled(Some(&cancel_rx), self.background_cpu_budget.acquire()).await
        else {
            return Err("intro detection cancelled".into());
        };
        let _cpu_permit = cpu_permit.map_err(|_| "background CPU budget closed".to_string())?;
        if *cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let mut command = media_command(&self.ffmpeg_path);
        command
            .arg("-nostdin")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-threads")
            .arg("1")
            .arg("-filter_threads")
            .arg("1");
        if is_remote {
            command.args(["-rw_timeout", "30000000"]);
        }
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("spawn ffmpeg {}: {error}", self.ffmpeg_path.display()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "capture ffmpeg stdout failed".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "capture ffmpeg stderr failed".to_string())?;
        let run = async {
            tokio::join!(
                read_command_pipe(stdout),
                read_command_pipe(stderr),
                child.wait()
            )
        };
        const INTRO_FFMPEG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
        tokio::select! {
            timed = tokio::time::timeout(INTRO_FFMPEG_TIMEOUT, run) => {
                let (stdout, stderr, status) = timed.map_err(|_| {
                    "ffmpeg intro decode timed out after 120s".to_string()
                })?;
                let stdout = stdout?;
                let stderr = stderr?;
                Ok(CmdOutput {
                    code: status
                        .map_err(|error| format!("wait for ffmpeg failed: {error}"))?
                        .code()
                        .unwrap_or(-1),
                    stdout,
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                })
            }
            _ = cancel_rx.wait_for(|is_cancelled| *is_cancelled) => {
                // Dropping `run` drops `child` which has `kill_on_drop(true)`
                // and immediately terminates the in-flight FFmpeg decode.
                Err("intro detection cancelled".into())
            }
        }
    }

    async fn fpcalc(&self, args: &[String]) -> std::result::Result<CmdOutput, String> {
        if *self.cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let _analysis_permit = self.analysis_gate.acquire().await;
        let Some(cpu_permit) = until_cancelled(
            Some(&self.cancel_rx),
            Arc::clone(&self.background_cpu_budget).acquire_owned(),
        )
        .await
        else {
            return Err("intro detection cancelled".into());
        };
        let cpu_permit = cpu_permit.map_err(|_| "background CPU budget closed".to_string())?;
        if *self.cancel_rx.borrow() {
            return Err("intro detection cancelled".into());
        }
        let args = args.to_vec();
        tokio::task::spawn_blocking(move || {
            let result = fingerprint_pcm(&args);
            drop(cpu_permit);
            result
        })
        .await
        .map_err(|error| format!("fingerprint worker panicked: {error}"))?
    }
}

async fn read_command_pipe<R>(pipe: R) -> std::result::Result<Vec<u8>, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    tokio::pin!(pipe);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = pipe
            .read(&mut chunk)
            .await
            .map_err(|error| format!("read ffmpeg diagnostics failed: {error}"))?;
        if read == 0 {
            break;
        }
        let remaining = MAX_MEDIA_COMMAND_OUTPUT_BYTES.saturating_sub(bytes.len() as u64) as usize;
        bytes.extend_from_slice(&chunk[..read.min(remaining)]);
    }
    Ok(bytes)
}

fn fingerprint_pcm(args: &[String]) -> std::result::Result<CmdOutput, String> {
    let rate = required_arg(args, "-rate")?
        .parse::<u32>()
        .map_err(|error| error.to_string())?;
    let channels = required_arg(args, "-channels")?
        .parse::<u32>()
        .map_err(|error| error.to_string())?;
    let length = required_arg(args, "-length")?
        .parse::<usize>()
        .map_err(|error| error.to_string())?;
    let path = args
        .last()
        .ok_or_else(|| "fpcalc input path is missing".to_string())?;
    let limit = length
        .saturating_mul(rate as usize)
        .saturating_mul(channels as usize);
    let byte_limit = limit.saturating_mul(std::mem::size_of::<i16>());
    if byte_limit > MAX_FINGERPRINT_PCM_BYTES {
        return Err("decoded PCM exceeds the fingerprint memory limit".into());
    }
    let mut raw = Vec::with_capacity(byte_limit.min(8 * 1024 * 1024));
    // runtime-guard: allow-blocking(spawn_blocking-pcm-fingerprint)
    std::fs::File::open(path)
        .map_err(|error| format!("open PCM {path}: {error}"))?
        .take(byte_limit.saturating_add(1) as u64)
        .read_to_end(&mut raw)
        .map_err(|error| format!("read PCM {path}: {error}"))?;
    if raw.len() > byte_limit {
        return Err("decoded PCM exceeds the requested fingerprint window".into());
    }
    let samples: Vec<i16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .take(limit)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    if samples.is_empty() {
        return Err("decoded PCM is empty".into());
    }
    let duration = samples.len() as f64 / (rate as f64 * channels as f64);
    let mut fingerprinter = Fingerprinter::new(&Configuration::preset_test2());
    fingerprinter
        .start(rate, channels)
        .map_err(|error| format!("start chromaprint: {error:?}"))?;
    fingerprinter.consume(&samples);
    fingerprinter.finish();
    let fingerprint = fingerprinter.fingerprint();
    if fingerprint.is_empty() {
        return Err("chromaprint returned an empty fingerprint".into());
    }
    Ok(CmdOutput {
        code: 0,
        stdout: serde_json::to_vec(&json!({ "duration": duration, "fingerprint": fingerprint }))
            .map_err(|error| error.to_string())?,
        stderr: String::new(),
    })
}

fn required_arg<'a>(args: &'a [String], flag: &str) -> std::result::Result<&'a str, String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
        .ok_or_else(|| format!("fpcalc argument {flag} is missing"))
}

#[cfg(test)]
mod tests {
    use super::{fingerprint_pcm, ms_to_ticks};

    #[test]
    fn marker_ticks_use_emby_timebase() {
        assert_eq!(ms_to_ticks(12_345), 123_450_000);
    }

    #[test]
    fn pure_rust_fingerprint_produces_fpcalc_shape() {
        let path =
            std::env::temp_dir().join(format!("linlang-fingerprint-{}.pcm", uuid::Uuid::new_v4()));
        // Chromaprint intentionally emits no hashes for sub-frame audio. Use a
        // realistic detection window rather than a one-second synthetic clip.
        let samples = (0..(22_050usize * 20))
            .flat_map(|i| {
                (((i as f32 * 0.2).sin() * i16::MAX as f32 * 0.4).round() as i16).to_le_bytes()
            })
            .collect::<Vec<_>>();
        std::fs::write(&path, samples).unwrap();
        let args = vec![
            "-raw".into(),
            "-json".into(),
            "-length".into(),
            "20".into(),
            "-rate".into(),
            "22050".into(),
            "-channels".into(),
            "1".into(),
            "-format".into(),
            "s16le".into(),
            path.to_string_lossy().into_owned(),
        ];
        let output = fingerprint_pcm(&args).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            value["fingerprint"]
                .as_array()
                .is_some_and(|values| !values.is_empty())
        );
        let _ = std::fs::remove_file(path);
    }
}
