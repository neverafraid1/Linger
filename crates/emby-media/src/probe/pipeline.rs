use super::*;

/// Unified media-info resolution pipeline shared by scanner ingestion,
/// on-demand `PlaybackInfo`, and manual metadata refreshes.
pub async fn resolve_media_probe(req: MediaProbeRequest<'_>) -> AppResult<Option<ProbeResult>> {
    let resolved_target = req.source.as_ffmpeg_input();

    // 1. Try pre-computed `-mediainfo.json` sidecar unless force-reprobing.
    if req.intent != ProbeIntent::ForceRefresh
        && req.prefer_sidecar
        && let Some(media_path) = req.media_path
        && let Some(sidecar) = probe_mediainfo_sidecar_with_hints(
            media_path,
            &resolved_target,
            req.check_central_sidecar.then_some(req.data_dir),
            req.known_sibling_sidecar,
            req.known_local_file_size,
        )
        .await
    {
        if req.intent != ProbeIntent::Playback || sidecar.is_complete_for_playback() {
            return Ok(Some(sidecar));
        }
        tracing::debug!(
            path = %media_path.display(),
            "Skipping incomplete mediainfo sidecar during PlaybackInfo; falling back to live probe"
        );
    }

    if !req.allow_live_probe {
        return Ok(None);
    }
    if req.intent == ProbeIntent::Scan && req.source.is_remote() && !req.allow_remote_strm_probe {
        return Ok(None);
    }

    // Unknown schemes can have valid offline sidecars, but must not be
    // passed to libavformat as local paths or implicitly enabled protocols.
    if req.source.is_remote() && !crate::strm::is_remote_media_url(&resolved_target) {
        return Err(AppError::ValidationError(
            "Unsupported remote media protocol".into(),
        ));
    }

    // 2. Acquire background concurrency permits BEFORE taking the shared
    // process-wide FFmpeg `probe_semaphore` so waiting/sleeping background
    // scan tasks never starve foreground `PlaybackInfo` probes:
    //   `background_probe_gate` -> remote STRM pacing -> `background_cpu_budget`
    //   (Scan only) -> `probe_semaphore` right before launching FFmpeg.
    let gate_permit = match req.background_probe_gate {
        Some(gate) if req.intent != ProbeIntent::Playback => Some(gate.acquire().await),
        _ => None,
    };
    if req.intent != ProbeIntent::Playback
        && req.source.is_remote()
        && let Some(throttle) = req.remote_strm_throttle
    {
        throttle.pace(req.remote_strm_interval_ms).await;
    }

    // Acquire the shared background CPU budget ONLY for background scan probes
    // and AFTER remote STRM pacing so rate-limit sleeping never occupies a CPU
    // slot. Foreground PlaybackInfo probes always bypass this budget.
    let cpu_permit = match req.background_cpu_budget {
        Some(budget) if req.intent == ProbeIntent::Scan => Some(
            Arc::clone(budget)
                .acquire_owned()
                .await
                .map_err(|_| AppError::InternalError("Background CPU budget closed".into()))?,
        ),
        _ => None,
    };

    let probe_permit = Arc::clone(req.probe_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| AppError::InternalError("Probe semaphore closed".into()))?;

    // Dropping the async caller cannot interrupt a running FFmpeg probe.
    // Move `probe_permit` and `cpu_permit` into `spawn_blocking` so they remain
    // held if the caller is cancelled mid-probe, then drop them immediately
    // once probing completes so follow-up HEAD / sidecar disk I/O does not hold
    // FFmpeg or CPU slots.
    let is_remote = req.source.is_remote();
    let input = resolved_target.clone();
    let (result, (_gate_permit, probe_permit, cpu_permit)) =
        tokio::task::spawn_blocking(move || {
            (
                probe_sync(&input, is_remote),
                (gate_permit, probe_permit, cpu_permit),
            )
        })
        .await
        .map_err(|e| AppError::InternalError(format!("Probe task panicked: {e}")))?;
    drop(probe_permit);
    drop(cpu_permit);
    let mut result = result?;
    complete_probe_metadata(&mut result, &resolved_target, is_remote).await;

    // 3. Persist sanitized `-mediainfo.json` sidecar if enabled.
    if req.persist_mode != emby_core::state::MediaInfoPersistMode::Off
        && let Some(media_path) = req.media_path
        && let Err(error) =
            persist_mediainfo_sidecar(req.persist_mode, req.data_dir, media_path, &result).await
    {
        tracing::warn!(
            path = %media_path.display(),
            %error,
            "Failed to persist mediainfo sidecar after probe"
        );
    }

    Ok(Some(result))
}

async fn complete_probe_metadata(result: &mut ProbeResult, input: &str, is_remote: bool) {
    if is_remote && result.source_info.size.is_none() {
        result.source_info.size = remote_content_length(input).await;
    }
    if result.source_info.bitrate.is_none()
        && let (Some(size), Some(ticks)) =
            (result.source_info.size, result.source_info.run_time_ticks)
    {
        result.source_info.bitrate = estimate_bitrate_from_size_and_ticks(size, ticks);
    }
}

async fn remote_content_length(url: &str) -> Option<i64> {
    // Probes can be triggered in batches after a scan. Reuse keep-alive
    // connections rather than opening a new TCP/TLS connection for every
    // fallback HEAD request; the media source is persisted after a successful
    // probe, so this remains one lightweight metadata request per item.
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .ok()
    });
    let client = client.as_ref()?;
    let response = client.head(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
}
