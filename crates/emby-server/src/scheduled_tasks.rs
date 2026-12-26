//! Claim, supervise and finish scheduled work, including queued scans.

use std::{sync::Arc, time::Duration};

use emby_app::scrobble::{ScrobbleProvider, SyncDirection, run_scheduled_provider_sync};
use emby_core::jobs::CancelReason;
use emby_core::state::{AppState, TaskCancellationGuard};
use emby_db::repo::tasks;
use tokio::sync::{oneshot, watch};
use tracing::{error, info, warn};

use crate::scanner_service::{PendingScanQueue, ScheduledRefresh, queue_scan_request};
use crate::{intro_detection, video_previews};

fn emit_task_completion_webhook(
    state: &AppState,
    completion: emby_db::repo::tasks::TaskCompletion,
) {
    let kind = match completion.status {
        emby_db::repo::tasks::TaskCompletionStatus::Completed => {
            emby_core::webhook::TaskWebhookKind::Completed
        }
        emby_db::repo::tasks::TaskCompletionStatus::Failed => {
            emby_core::webhook::TaskWebhookKind::Failed
        }
        emby_db::repo::tasks::TaskCompletionStatus::Cancelled => {
            emby_core::webhook::TaskWebhookKind::Cancelled
        }
    };
    state.emit_webhook(emby_core::webhook::WebhookEvent::ScheduledTask {
        kind,
        task_id: completion.id,
        task_name: completion.name,
        task_key: completion.key,
        error_message: completion.error_message,
    });
}

pub(crate) fn spawn_supervised_scheduled_task<F>(state: AppState, key: String, task_fut: F)
where
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let Some(mut claim) = state.take_claimed_task(&key) else {
        // Shutdown already took ownership while the event was in transit.
        return;
    };
    tokio::spawn(async move {
        let mut shutdown_rx = state.subscribe_job_shutdown();
        let outcome = run_scheduled_worker(
            &key,
            task_fut,
            &mut claim.cancel_rx,
            &mut shutdown_rx,
            tokio::time::sleep,
        )
        .await;
        // The first cancellation determines the persisted reason and webhook.
        let reason = *claim.cancel_rx.borrow();
        finish_scheduled_task(&state, &key, outcome, reason).await;
        drop(claim);
    });
}

/// Drain claims independently of the watcher, which may be blocked on filesystem I/O.
pub(crate) fn cancel_queued_scheduled_tasks(state: &AppState) {
    for key in state.claimed_task_keys() {
        let Some(claim) = state.take_claimed_task(&key) else {
            continue;
        };
        let state = state.clone();
        tokio::spawn(async move {
            let reason = claim
                .cancel_rx
                .borrow()
                .unwrap_or(CancelReason::ServerShutdown);
            finish_scheduled_task(&state, &key, Ok(()), Some(reason)).await;
            drop(claim);
        });
    }
}

const SCHEDULED_TASK_SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

async fn run_scheduled_worker<F, S>(
    key: &str,
    task_fut: F,
    cancel_rx: &mut watch::Receiver<Option<CancelReason>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    sleep: impl FnOnce(Duration) -> S,
) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>> + Send + 'static,
    S: std::future::Future<Output = ()>,
{
    if cancel_rx.borrow().is_some() {
        return Ok(());
    }
    let mut handle = tokio::spawn(task_fut);
    let force_abort = async {
        let _ = cancel_rx.changed().await;
        // A manual cancellation still needs to refresh counts and invalidate
        // caches. Only shutdown puts a deadline on that cooperative cleanup.
        if *cancel_rx.borrow() == Some(CancelReason::UserRequested) {
            let _ = shutdown_rx.wait_for(|&stopping| stopping).await;
        }
        sleep(SCHEDULED_TASK_SHUTDOWN_GRACE).await;
    };
    let result = tokio::select! {
        biased;
        result = &mut handle => result,
        _ = force_abort => {
            handle.abort();
            let _ = handle.await;
            return Ok(());
        }
    };
    result.map_err(|join_err| {
        let msg = if join_err.is_panic() {
            "Scheduled background task panicked"
        } else {
            "Scheduled background task was cancelled"
        };
        error!(task_key = %key, %join_err, "{msg}");
        msg.to_string()
    })?
}

const TASK_COMPLETION_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(400),
    Duration::from_millis(1000),
];

async fn retry_task_completion_write<T, E, F, Fut, S, SleepFut>(
    key: &str,
    delays: &[Duration],
    mut write_op: F,
    mut sleep_fn: S,
) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    S: FnMut(Duration) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    let mut attempt = 0usize;
    loop {
        match write_op().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let Some(&delay) = delays.get(attempt) else {
                    return Err(error);
                };
                attempt += 1;
                warn!(
                    task_key = %key,
                    attempt,
                    ?delay,
                    "Transient failure recording scheduled task completion; retrying: {error}"
                );
                sleep_fn(delay).await;
            }
        }
    }
}

async fn finish_scheduled_task(
    state: &AppState,
    key: &str,
    outcome: Result<(), String>,
    reason: Option<CancelReason>,
) {
    if reason.is_none()
        && let Err(error) = &outcome
    {
        warn!(task_key = %key, "Scheduled task failed: {error}");
    }
    let error_msg = outcome.as_ref().err().map(String::as_str);
    let completion = retry_task_completion_write(
        key,
        &TASK_COMPLETION_RETRY_DELAYS,
        || async {
            match reason {
                Some(CancelReason::ServerShutdown) => {
                    tasks::finish_cancelled_by_key(
                        &state.db,
                        key,
                        Some("SERVER_SHUTDOWN: Server shut down before this task completed."),
                    )
                    .await
                }
                Some(CancelReason::UserRequested) => {
                    tasks::finish_cancelled_by_key(&state.db, key, None).await
                }
                None => tasks::finish_by_key(&state.db, key, error_msg).await,
            }
        },
        tokio::time::sleep,
    )
    .await;
    match completion {
        Ok(Some(completion)) if reason != Some(CancelReason::ServerShutdown) => {
            emit_task_completion_webhook(state, completion);
        }
        Ok(_) => {}
        Err(error) => {
            error!(task_key = %key, "Cannot record scheduled task completion: {error}");
        }
    }
    state.notify_scheduled_tasks();
}

async fn register_task_unless_cancelling(
    state: &AppState,
    key: &str,
) -> Option<(watch::Receiver<bool>, TaskCancellationGuard)> {
    let registration = state.register_task_cancellation(key);
    if tasks::is_cancelling(&state.db, key).await.unwrap_or(false) {
        return None;
    }
    Some(registration)
}

// A scheduled refresh can spend its entire lifetime queued behind a slow scan.
// Supervise the wait as well as the scan so shutdown can settle either case.
async fn run_scheduled_refresh(
    state: AppState,
    pending: Arc<tokio::sync::Mutex<PendingScanQueue>>,
    notify: Arc<tokio::sync::Notify>,
) -> Result<(), String> {
    let key = tasks::REFRESH_LIBRARY_TASK_KEY;
    let Some((cancel_rx, _guard)) = register_task_unless_cancelling(&state, key).await else {
        return Ok(());
    };
    let (completion, result) = oneshot::channel();
    let refresh = ScheduledRefresh {
        cancel_rx,
        completion,
    };
    queue_scan_request(&pending, None, Some(refresh)).await;
    notify.notify_one();
    result
        .await
        .map_err(|_| "Library scan worker stopped".to_string())?
}

async fn run_refresh_external_lists_task(state: AppState, task_key: String) -> Result<(), String> {
    let Some((cancel_rx, _cancel_guard)) = register_task_unless_cancelling(&state, &task_key).await
    else {
        return Ok(());
    };
    let (succeeded, failed) =
        emby_app::external_lists::sync_due_external_lists_cancelable(&state, Some(&cancel_rx))
            .await
            .map_err(|err| format!("Failed to sync due external lists: {err}"))?;
    if *cancel_rx.borrow() {
        return Ok(());
    }
    match emby_app::smart_collections::refresh_all_smart_collections(&state).await {
        Ok(refreshed) if refreshed > 0 => {
            info!(
                refreshed,
                "Finished scheduled rule-based smart collection refresh"
            );
        }
        Ok(_) => {}
        Err(error) => {
            warn!(%error, "Failed to refresh rule-based smart collections during scheduled task");
        }
    }
    if succeeded > 0 || failed > 0 {
        info!(succeeded, failed, "Finished scheduled external list sync");
    }
    if succeeded == 0 && failed > 0 {
        return Err(format!("Failed to sync all {failed} due external list(s)"));
    }
    Ok(())
}

async fn run_refresh_library_covers_task(state: AppState, task_key: String) -> Result<(), String> {
    let Some((cancel_rx, _cancel_guard)) = register_task_unless_cancelling(&state, &task_key).await
    else {
        return Ok(());
    };
    let outcome = emby_app::cover_generator::generate_batch_covers(
        &state,
        None,
        false,
        Some(cancel_rx.clone()),
        Some(&task_key),
    )
    .await
    .map_err(|err| format!("Failed to refresh library and collection covers: {err}"))?;
    if *cancel_rx.borrow() {
        return Ok(());
    }
    if outcome.failed > 0 {
        warn!(
            generated = outcome.generated,
            skipped_manual = outcome.skipped_manual,
            skipped_excluded = outcome.skipped_excluded,
            failed = outcome.failed,
            "Finished scheduled library and collection cover refresh with failures"
        );
    } else if outcome.generated > 0 {
        info!(
            generated = outcome.generated,
            skipped_manual = outcome.skipped_manual,
            skipped_excluded = outcome.skipped_excluded,
            "Finished scheduled library and collection cover refresh"
        );
    }
    if outcome.generated == 0 && outcome.failed > 0 {
        return Err(format!(
            "Failed to generate all {} cover target(s)",
            outcome.failed
        ));
    }
    Ok(())
}

async fn prune_playback_history(task_state: AppState, task_key: String) -> Result<(), String> {
    let Some((cancel_rx, _cancel_guard)) =
        register_task_unless_cancelling(&task_state, &task_key).await
    else {
        return Ok(());
    };
    let cfg = match emby_db::repo::settings::get(
        &task_state.db,
        emby_core::playback_reporting::PLAYBACK_REPORTING_SETTING_KEY,
    )
    .await
    {
        Ok(Some(raw)) => {
            emby_core::playback_reporting::PlaybackReportingConfig::from_json_str(&raw)
        }
        Ok(None) => emby_core::playback_reporting::PlaybackReportingConfig::default(),
        Err(err) => return Err(format!("Cannot load playback reporting config: {err}")),
    };
    if cfg.retention_days <= 0 {
        info!("Playback reporting retention_days is 0; skipping history prune");
        return Ok(());
    }
    let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(cfg.retention_days));
    let deleted = emby_db::repo::playback_reporting::delete_older_than_batched(
        &task_state.db,
        cutoff,
        1_000,
        Some(&cancel_rx),
    )
    .await
    .map_err(|err| format!("Failed to prune playback history: {err}"))?;
    if deleted > 0 {
        info!(
            deleted,
            retention_days = cfg.retention_days,
            "Pruned expired playback reporting records"
        );
    }
    Ok(())
}

pub(crate) fn dispatch_scheduled_task(
    state: &AppState,
    key: String,
    pending_scans: &Arc<tokio::sync::Mutex<PendingScanQueue>>,
    scan_notify: &Arc<tokio::sync::Notify>,
    scrobble_state: &Arc<emby_app::scrobble::ScrobbleState>,
) {
    let task_state = state.clone();
    let task_key = key.clone();
    let pending = Arc::clone(pending_scans);
    let notify = Arc::clone(scan_notify);
    let scrobble = Arc::clone(scrobble_state);
    spawn_supervised_scheduled_task(state.clone(), key, async move {
        let state = task_state;
        let key = task_key;
        let (provider, direction) = match key.as_str() {
            tasks::INTRO_MARKERS_TASK_KEY => {
                if intro_detection::tasks_is_cancelling(&state.db, &key).await {
                    return Ok(());
                }
                return intro_detection::detect_intro_markers_for_task(&state, None, Some(&key))
                    .await
                    .map_err(|error| error.to_string());
            }
            tasks::REFRESH_LIBRARY_TASK_KEY => {
                return run_scheduled_refresh(state, pending, notify).await;
            }
            tasks::REFRESH_CHAPTER_IMAGES_TASK_KEY => {
                return video_previews::extract_video_preview_thumbnails(&state, &key)
                    .await
                    .map_err(|error| error.to_string());
            }
            tasks::REFRESH_RECENT_EPISODES_TASK_KEY => {
                return crate::episode_catch_up::refresh_recent_episodes(&state, &key)
                    .await
                    .map_err(|error| error.to_string());
            }
            tasks::CLEAN_PLAYBACK_REPORTING_TASK_KEY => {
                return prune_playback_history(state, key).await;
            }
            tasks::REFRESH_EXTERNAL_LISTS_TASK_KEY => {
                return run_refresh_external_lists_task(state, key).await;
            }
            tasks::REFRESH_LIBRARY_COVERS_TASK_KEY => {
                return run_refresh_library_covers_task(state, key).await;
            }
            tasks::DUCKLOG_IMPORT_TASK_KEY => (ScrobbleProvider::DuckLog, SyncDirection::Import),
            tasks::TRAKT_IMPORT_TASK_KEY => (ScrobbleProvider::Trakt, SyncDirection::Import),
            tasks::DUCKLOG_EXPORT_TASK_KEY => (ScrobbleProvider::DuckLog, SyncDirection::Export),
            tasks::TRAKT_EXPORT_TASK_KEY => (ScrobbleProvider::Trakt, SyncDirection::Export),
            _ => return Err("Scheduled task is not implemented by Linlang.".into()),
        };
        let Some((mut cancel_rx, _guard)) = register_task_unless_cancelling(&state, &key).await
        else {
            return Ok(());
        };
        run_scheduled_provider_sync(&state, &scrobble, provider, &key, direction, &mut cancel_rx)
            .await
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scheduled_cleanup_has_a_deadline_only_after_shutdown() -> anyhow::Result<()> {
        use emby_core::jobs::JobCancellationRegistry;
        use futures_util::poll;

        let key = tasks::REFRESH_LIBRARY_TASK_KEY;
        for (reason, shutdown_at) in [
            (CancelReason::UserRequested, None),
            (CancelReason::ServerShutdown, Some(Duration::ZERO)),
            (CancelReason::UserRequested, Some(Duration::from_secs(2))),
        ] {
            let jobs = JobCancellationRegistry::new();
            let (mut cancel_rx, _guard) = jobs.register(key);
            let first_reason = cancel_rx.clone();
            let mut shutdown_rx = jobs.subscribe_shutdown();
            // Drive both timers with one virtual clock, without wall-clock sleeps.
            let (clock, mut now) = watch::channel(Duration::ZERO);
            let mut worker_clock = now.clone();
            let mut worker_cancel = cancel_rx.clone();
            let (cleaning, started) = oneshot::channel();
            let (cleaned, completed) = oneshot::channel();
            let cleanup_time = Duration::from_secs(4);
            let worker = async move {
                let _ = worker_cancel.wait_for(Option::is_some).await;
                let _ = cleaning.send(());
                let _ = worker_clock.wait_for(|&time| time >= cleanup_time).await;
                let _ = cleaned.send(());
                Ok(())
            };
            let sleep = |delay: Duration| {
                assert_eq!(shutdown_at, Some(*now.borrow()));
                assert_eq!(delay, Duration::from_secs(1));
                let deadline = *now.borrow() + delay;
                async move {
                    let _ = now.wait_for(|&time| time >= deadline).await;
                }
            };
            let supervisor =
                run_scheduled_worker(key, worker, &mut cancel_rx, &mut shutdown_rx, sleep);
            tokio::pin!(supervisor);
            assert!(poll!(&mut supervisor).is_pending());
            assert!(jobs.cancel(key, reason));
            assert!(poll!(&mut supervisor).is_pending());
            started.await?;

            if let Some(at) = shutdown_at {
                clock.send_replace(at);
                jobs.cancel_all(CancelReason::ServerShutdown);
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(at + Duration::from_millis(999));
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(at + Duration::from_secs(1));
            } else {
                clock.send_replace(Duration::from_secs(2));
                assert!(poll!(&mut supervisor).is_pending());
                clock.send_replace(cleanup_time);
            }
            let outcome = tokio::time::timeout(Duration::from_secs(1), supervisor).await?;
            assert_eq!(outcome, Ok(()));
            assert_eq!(completed.await.is_ok(), shutdown_at.is_none());
            assert_eq!(*first_reason.borrow(), Some(reason));
        }
        Ok(())
    }
    #[tokio::test]
    async fn scheduled_task_completion_retries_transient_db_failures_with_backoff() {
        let recorded_delays = std::sync::Mutex::new(Vec::new());
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let outcome = retry_task_completion_write(
            "RefreshLibrary",
            &TASK_COMPLETION_RETRY_DELAYS,
            || async {
                let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n < 2 {
                    Err("pool timed out")
                } else {
                    Ok("recorded")
                }
            },
            |delay| {
                recorded_delays.lock().unwrap().push(delay);
                async {}
            },
        )
        .await;
        assert_eq!(outcome, Ok("recorded"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            *recorded_delays.lock().unwrap(),
            vec![Duration::from_millis(150), Duration::from_millis(400)]
        );

        // Exhausting all 3 retries returns the final error after recording all 3 backoff steps.
        let recorded_all = std::sync::Mutex::new(Vec::new());
        let failed_attempts = std::sync::atomic::AtomicUsize::new(0);
        let err = retry_task_completion_write::<(), _, _, _, _, _>(
            "RefreshLibrary",
            &TASK_COMPLETION_RETRY_DELAYS,
            || async {
                failed_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err("connection closed")
            },
            |delay| {
                recorded_all.lock().unwrap().push(delay);
                async {}
            },
        )
        .await;
        assert_eq!(err, Err("connection closed"));
        assert_eq!(failed_attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(
            *recorded_all.lock().unwrap(),
            TASK_COMPLETION_RETRY_DELAYS.to_vec()
        );
    }
}
