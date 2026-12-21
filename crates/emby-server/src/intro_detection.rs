use std::{
    collections::BTreeMap,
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
use emby_core::state::{AppState, WsMessage};
use emby_db::repo::{items, libraries};
use emby_dto::{enums::MarkerType as EmbyMarkerType, media_source::ChapterInfo};
use emby_media::process::configure_media_process;
use rusty_chromaprint::{Configuration, Fingerprinter};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tracing::{info, warn};
use uuid::Uuid;

const TICKS_PER_MILLISECOND: i64 = 10_000;
const MAX_MEDIA_COMMAND_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_FINGERPRINT_PCM_BYTES: usize = 64 * 1024 * 1024;
// Marker detection is optional, batch work. A single 4K decoder can otherwise
// retain hundreds of MiB, so do not let this background feature compete with
// playback or the web UI.
const INTRO_DETECTION_FFMPEG_CONCURRENCY: usize = 1;

struct CancellationMonitor(Option<tokio::task::JoinHandle<()>>);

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
pub async fn detect_intro_markers(state: &AppState, library_scope: Option<Uuid>) -> Result<()> {
    detect_intro_markers_for_task(state, library_scope, None).await
}

pub async fn detect_intro_markers_for_task(
    state: &AppState,
    library_scope: Option<Uuid>,
    task_key: Option<&str>,
) -> Result<()> {
    let _run_permit = state
        .intro_detection_semaphore
        .acquire()
        .await
        .map_err(|_| anyhow!("intro detection worker is unavailable"))?;
    let enabled_libraries = libraries::get_all(&state.db)
        .await?
        .into_iter()
        .filter(|library| library.r#type.eq_ignore_ascii_case("tvshows"))
        .filter(|library| {
            library
                .options
                .get("EnableMarkerDetection")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .filter(|library| library_scope.is_none_or(|id| id == library.id))
        .collect::<Vec<_>>();
    if enabled_libraries.is_empty() {
        return Ok(());
    }
    // A scheduled all-library run shares one pipeline, so honor the most
    // conservative library limit rather than exceeding a library's setting.
    let configured_fingerprint_concurrency = enabled_libraries
        .iter()
        .map(|library| post_scan_task_concurrency(&library.options))
        .min()
        .unwrap_or(2);
    let fingerprint_concurrency =
        configured_fingerprint_concurrency.min(INTRO_DETECTION_FFMPEG_CONCURRENCY);
    if configured_fingerprint_concurrency > fingerprint_concurrency {
        warn!(
            configured = configured_fingerprint_concurrency,
            effective = fingerprint_concurrency,
            "Limiting background intro detection concurrency to protect playback resources"
        );
    }
    let enabled_library_ids: Vec<Uuid> =
        enabled_libraries.iter().map(|library| library.id).collect();
    let series = items::list_marker_series(&state.db, &enabled_library_ids).await?;
    if series.is_empty() {
        return Ok(());
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let mut _task_cancel_guard = None;
    let _cancellation_monitor = if let Some(task_key) = task_key {
        let (mut cancel_rx, guard) = state.register_task_cancellation(task_key);
        _task_cancel_guard = Some(guard);
        // Perform one DB check after registering the watch channel so a cancel
        // request that arrived before registration is still observed.
        if tasks_is_cancelling(&state.db, task_key).await {
            cancelled.store(true, Ordering::Relaxed);
            CancellationMonitor(None)
        } else {
            let cancelled = Arc::clone(&cancelled);
            CancellationMonitor(Some(tokio::spawn(async move {
                if cancel_rx
                    .wait_for(|is_cancelled| *is_cancelled)
                    .await
                    .is_ok()
                {
                    cancelled.store(true, Ordering::Relaxed);
                }
            })))
        }
    } else {
        CancellationMonitor(None)
    };
    let runner: Arc<dyn MediaRunner> = Arc::new(LingerMediaRunner {
        ffmpeg_path: state.ffmpeg_path().await,
        environment: state.ffmpeg_environment().await,
        io_semaphore: Arc::clone(&state.io_semaphore),
        background_budget: Arc::clone(&state.background_budget),
    });

    for series in series {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let episodes = items::list_marker_episodes(&state.db, series.id).await?;
        let mut seasons = BTreeMap::<i32, Vec<EpisodeInput>>::new();
        let mut episode_public_ids = std::collections::HashMap::new();
        for episode in episodes {
            episode_public_ids.insert(episode.id, episode.public_id);
            let Some(stream_url) = episode
                .extra_data
                .get("StrmTarget")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or(episode.path)
            else {
                continue;
            };
            let Some(duration_ms) = episode
                .run_time_ticks
                .filter(|ticks| *ticks > 0)
                .and_then(|ticks| u64::try_from(ticks / TICKS_PER_MILLISECOND).ok())
                .filter(|duration| *duration > 0)
            else {
                continue;
            };
            let season = episode.parent_index_number.unwrap_or(0);
            seasons.entry(season).or_default().push(EpisodeInput {
                id: episode.id.to_string(),
                stream_url,
                duration_ms,
                season,
                episode: episode.index_number.unwrap_or(0),
                headers: None,
            });
        }
        if seasons.is_empty() {
            continue;
        }
        let show = ShowInput {
            title: series.name,
            external_ids: external_ids(&series.provider_ids, series.id),
            kind: MediaKind::Tv,
            seasons: seasons
                .into_iter()
                .map(|(season_number, episodes)| SeasonInput {
                    season_number,
                    episodes,
                })
                .collect(),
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
            let Ok(item_id) = Uuid::parse_str(&result.episode_id) else {
                continue;
            };
            if persist_markers(&state.db, item_id, &result.markers).await?
                && let Some(public_id) = episode_public_ids.get(&item_id)
            {
                updated.push(public_id.to_string());
            }
        }
        for chunk in updated.chunks(1_000) {
            state.broadcast_ws(WsMessage {
                message_type: "LibraryChanged".into(),
                data: json!({
                    "ItemsAdded": [], "ItemsRemoved": [], "ItemsUpdated": chunk,
                    "FoldersAddedTo": [], "FoldersRemovedFrom": [], "IsEmpty": false,
                }),
                message_id: Uuid::new_v4().to_string(),
            });
        }
        if !updated.is_empty() {
            info!(
                count = updated.len(),
                "Persisted detected intro/outro markers"
            );
        }
    }
    Ok(())
}

async fn tasks_is_cancelling(pool: &emby_db::PgPool, task_key: &str) -> bool {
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

fn post_scan_task_concurrency(options: &Value) -> usize {
    options
        .get("LingerPostScanTaskConcurrency")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(2)
        .clamp(1, 16)
}

fn external_ids(provider_ids: &Value, series_id: Uuid) -> Vec<String> {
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
        // butu uses this only to label the result. Linger never sends it to a
        // provider and stores the markers against the episode UUID instead.
        ids.push(format!("tmdb://linger-{series_id}"));
    }
    ids
}

async fn persist_markers(
    pool: &emby_db::PgPool,
    item_id: Uuid,
    markers: &[butu_markers::DetectedMarker],
) -> Result<bool> {
    let Some(row) = items::get_by_id(pool, item_id).await? else {
        return Ok(false);
    };
    let intro = markers
        .iter()
        .find(|marker| marker.marker_type == DetectedMarkerType::Intro);
    let credits = markers
        .iter()
        .find(|marker| marker.marker_type == DetectedMarkerType::Credits);
    if intro.is_none() && credits.is_none() {
        return Ok(false);
    }

    let mut chapters: Vec<ChapterInfo> =
        serde_json::from_value(row.chapters.clone()).unwrap_or_default();
    chapters.retain(|chapter| {
        !matches!(
            chapter.marker_type,
            Some(
                EmbyMarkerType::IntroStart
                    | EmbyMarkerType::IntroEnd
                    | EmbyMarkerType::CreditsStart
            )
        )
    });
    let mut extra_data = row.extra_data.as_object().cloned().unwrap_or_default();
    for key in ["IntroStartTicks", "IntroEndTicks", "CreditsStartTicks"] {
        extra_data.remove(key);
    }
    if let Some(marker) = intro {
        let start = ms_to_ticks(marker.start_ms);
        let end = ms_to_ticks(marker.end_ms);
        if end > start {
            chapters.push(marker_chapter(
                start,
                "IntroStart",
                EmbyMarkerType::IntroStart,
            ));
            chapters.push(marker_chapter(end, "IntroEnd", EmbyMarkerType::IntroEnd));
            extra_data.insert("IntroStartTicks".into(), json!(start));
            extra_data.insert("IntroEndTicks".into(), json!(end));
        }
    }
    if let Some(marker) = credits {
        let start = ms_to_ticks(marker.start_ms);
        chapters.push(marker_chapter(
            start,
            "CreditsStart",
            EmbyMarkerType::CreditsStart,
        ));
        extra_data.insert("CreditsStartTicks".into(), json!(start));
    }
    chapters.sort_by_key(|chapter| chapter.start_position_ticks);
    for (index, chapter) in chapters.iter_mut().enumerate() {
        chapter.chapter_index = Some(index as i32);
    }

    items::update_chapters_and_extra_data(
        pool,
        item_id,
        &serde_json::to_value(chapters)?,
        &Value::Object(extra_data),
    )
    .await?;
    Ok(true)
}

fn marker_chapter(
    start_position_ticks: i64,
    name: &str,
    marker_type: EmbyMarkerType,
) -> ChapterInfo {
    ChapterInfo {
        start_position_ticks,
        name: Some(name.into()),
        marker_type: Some(marker_type),
        ..Default::default()
    }
}

fn ms_to_ticks(ms: u64) -> i64 {
    ms.saturating_mul(TICKS_PER_MILLISECOND as u64)
        .min(i64::MAX as u64) as i64
}

struct LingerMediaRunner {
    ffmpeg_path: PathBuf,
    environment: Vec<(String, String)>,
    io_semaphore: Arc<tokio::sync::Semaphore>,
    background_budget: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl MediaRunner for LingerMediaRunner {
    async fn ffmpeg(&self, args: &[String]) -> std::result::Result<CmdOutput, String> {
        let _permit = self
            .io_semaphore
            .acquire()
            .await
            .map_err(|_| "media I/O limiter is unavailable".to_string())?;
        let _budget_permit = self
            .background_budget
            .acquire()
            .await
            .map_err(|_| "background work budget is unavailable".to_string())?;
        let mut command = tokio::process::Command::new(&self.ffmpeg_path);
        command.kill_on_drop(true);
        configure_media_process(
            command
                .arg("-nostdin")
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("error")
                .arg("-threads")
                .arg("1")
                .arg("-filter_threads")
                .arg("1")
                .args(args),
            &self.environment,
        );
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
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
        let (stdout, stderr, status) = tokio::join!(
            read_command_pipe(stdout),
            read_command_pipe(stderr),
            child.wait()
        );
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

    async fn fpcalc(&self, args: &[String]) -> std::result::Result<CmdOutput, String> {
        let _budget_permit = self
            .background_budget
            .acquire()
            .await
            .map_err(|_| "background work budget is unavailable".to_string())?;
        let args = args.to_vec();
        tokio::task::spawn_blocking(move || fingerprint_pcm(&args))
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
    std::fs::File::open(path)
        .map_err(|error| format!("open PCM {path}: {error}"))?
        .take(byte_limit.saturating_add(1) as u64)
        .read_to_end(&mut raw)
        .map_err(|error| format!("read PCM {path}: {error}"))?;
    if raw.len() > byte_limit {
        return Err("decoded PCM exceeds the requested fingerprint window".into());
    }
    let samples: Vec<i16> = raw
        .chunks_exact(2)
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
            std::env::temp_dir().join(format!("linger-fingerprint-{}.pcm", uuid::Uuid::new_v4()));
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
