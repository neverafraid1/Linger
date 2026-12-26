use super::*;

impl TranscodeManager {
    pub(super) fn track_child(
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
}

pub(super) fn redacted_ffmpeg_args(args: &[String]) -> Vec<String> {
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

pub(super) fn spawn_stderr_monitor(stderr: ChildStderr, session_id: String, mode: &'static str) {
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

pub(super) fn append_bounded_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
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
