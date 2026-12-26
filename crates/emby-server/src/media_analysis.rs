//! Acquire background analysis resources in the same order for preview and intro jobs.
use emby_core::concurrency::{DynamicGate, DynamicGatePermit, RemoteStrmThrottle, until_cancelled};
use std::sync::Arc;
use tokio::sync::{Semaphore, SemaphorePermit, watch};

pub(crate) struct AnalysisPermits<'a> {
    _cpu: SemaphorePermit<'a>,
    _io: SemaphorePermit<'a>,
    _analysis: DynamicGatePermit,
}

pub(crate) async fn acquire<'a>(
    gate: &Arc<DynamicGate>,
    io: &'a Semaphore,
    cpu: &'a Semaphore,
    throttle: &RemoteStrmThrottle,
    remote_interval_ms: Option<u64>,
    cancel: Option<&watch::Receiver<bool>>,
) -> Result<Option<AnalysisPermits<'a>>, &'static str> {
    let Some(analysis) = until_cancelled(cancel, gate.acquire()).await else {
        return Ok(None);
    };
    let Some(io) = until_cancelled(cancel, io.acquire()).await else {
        return Ok(None);
    };
    let io = io.map_err(|_| "media I/O limiter is unavailable")?;
    if let Some(ms) = remote_interval_ms
        && until_cancelled(cancel, throttle.pace(ms)).await.is_none()
    {
        return Ok(None);
    }
    let Some(cpu) = until_cancelled(cancel, cpu.acquire()).await else {
        return Ok(None);
    };
    let cpu = cpu.map_err(|_| "background CPU budget closed")?;
    if cancel.is_some_and(|rx| *rx.borrow()) {
        return Ok(None);
    }
    Ok(Some(AnalysisPermits {
        _analysis: analysis,
        _io: io,
        _cpu: cpu,
    }))
}

pub(crate) async fn report_progress(
    pool: &emby_db::PgPool,
    key: &str,
    done: i64,
    total: i64,
    throttle: Option<&crate::workers::ProgressThrottle>,
) {
    let progress = (done as f32 * 100.0 / total.max(1) as f32).min(100.0);
    if throttle.is_none_or(|limit| limit.should_report(progress, done >= total))
        && let Err(error) = emby_db::repo::tasks::set_progress_by_key(pool, key, progress).await
    {
        tracing::warn!(task_key = key, %error, "Failed to update media analysis progress");
    }
}
