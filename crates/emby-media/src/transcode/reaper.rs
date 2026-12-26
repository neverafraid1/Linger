use super::*;

impl TranscodeManager {
    pub(super) fn ensure_hls_reaper(&self) {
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
}

pub(super) async fn reap_hls_outputs(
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

pub(super) async fn remove_hls_dir(dir: &std::path::Path) {
    if let Err(error) = tokio::fs::remove_dir_all(dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!("Failed to clean up HLS dir {}: {error}", dir.display());
    }
}
