//! One execution path for scans, resumed work, catch-up and manual identification.

use std::sync::LazyLock;

use emby_core::concurrency::{KeyedAsyncLocks, until_cancelled};
use emby_core::error::{AppError, AppResult};
use emby_core::state::AppState;
use emby_db::repo::{items, scrape_tracking};
pub use emby_metadata::scraper::ScrapeRequest;
use emby_metadata::scraper::{ScrapeOutcome, scrape_item_full};
use tokio::sync::{OwnedMutexGuard, watch};

// Serialize an automatic attempt with a manual one for the same version,
// including the final queue acknowledgement, without holding a DB connection.
static VERSION_LOCKS: LazyLock<KeyedAsyncLocks<i64>> = LazyLock::new(KeyedAsyncLocks::default);

/// Acquire the per-version scrape serialization guard for `version_id` so an
/// in-flight background auto-scrape finishes before a manual Identify mutates
/// provider bindings and refreshes metadata.
pub async fn lock_version_scrape(version_id: i64) -> OwnedMutexGuard<()> {
    VERSION_LOCKS.lock_for(version_id).lock_owned().await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeMode {
    Queued,
    CatchUp,
    Manual,
    LocalSidecarOnly,
}

async fn eligible(
    request: &ScrapeRequest<'_>,
    state: &AppState,
    mode: ScrapeMode,
) -> AppResult<bool> {
    match mode {
        ScrapeMode::Manual | ScrapeMode::LocalSidecarOnly => Ok(true),
        ScrapeMode::Queued => {
            scrape_tracking::scrape_queue_item_due(&state.db, request.item_id).await
        }
        ScrapeMode::CatchUp => {
            let Some(id) = items::entity_id_for_version(&state.db, request.item_id).await? else {
                return Ok(false);
            };
            Ok(!scrape_tracking::is_scrape_in_backoff(&state.db, id).await?)
        }
    }
}

/// Identify passes its existing guard to keep the version locked through the refresh.
pub async fn manual(
    request: ScrapeRequest<'_>,
    state: &AppState,
    guard: Option<OwnedMutexGuard<()>>,
) -> AppResult<ScrapeOutcome> {
    run_inner(request, state, ScrapeMode::Manual, None, guard)
        .await?
        .ok_or_else(|| AppError::ServiceUnavailable("Metadata refresh cancelled".into()))
}

pub async fn run(
    request: ScrapeRequest<'_>,
    state: &AppState,
    mode: ScrapeMode,
    cancel: Option<&watch::Receiver<bool>>,
) -> AppResult<Option<ScrapeOutcome>> {
    run_inner(request, state, mode, cancel, None).await
}

async fn run_inner(
    request: ScrapeRequest<'_>,
    state: &AppState,
    mode: ScrapeMode,
    cancel: Option<&watch::Receiver<bool>>,
    existing_guard: Option<OwnedMutexGuard<()>>,
) -> AppResult<Option<ScrapeOutcome>> {
    let shutdown;
    let cancel = match cancel {
        Some(rx) => Some(rx),
        None => {
            shutdown = state.subscribe_job_shutdown();
            Some(&shutdown)
        }
    };
    let _guard = match existing_guard {
        Some(guard) => guard,
        None => {
            let lock = VERSION_LOCKS.lock_for(request.item_id);
            let Some(guard) = until_cancelled(cancel, lock.lock_owned()).await else {
                return Ok(None);
            };
            guard
        }
    };
    let Some(_permit) = until_cancelled(cancel, state.metadata_scrape_gate.acquire()).await else {
        return Ok(None);
    };
    if !eligible(&request, state, mode).await? {
        return Ok(None);
    }
    let mut owned_opts;
    let effective_options =
        if matches!(mode, ScrapeMode::LocalSidecarOnly) && !request.options.local_sidecar_only {
            owned_opts = request.options.clone();
            owned_opts.local_sidecar_only = true;
            &owned_opts
        } else {
            request.options
        };
    let item_id = request.item_id;
    let attempt = scrape_item_full(
        &state.db,
        &state.config.cache_dir,
        ScrapeRequest {
            options: effective_options,
            ..request
        },
    );
    // Cancellation leaves durable work pending, without consuming a retry.
    let Some(result) = until_cancelled(cancel, attempt).await else {
        return Ok(None);
    };
    let outcome = result.map_err(|error| {
        AppError::InternalError(scrape_tracking::sanitize_scrape_error(&error.to_string()))
    })?;
    crate::posterizarr::dispatcher::emit_for_outcome(
        state,
        item_id,
        &outcome,
        effective_options.replace_images,
    )
    .await;
    Ok(Some(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn lock_version_scrape_serializes_same_version_without_blocking_distinct_versions() {
        let version_id = -9_001_001_i64;
        let other_version_id = -9_001_002_i64;
        let guard = lock_version_scrape(version_id).await;

        // Distinct version lock acquires immediately.
        let other_guard = lock_version_scrape(other_version_id).await;
        drop(other_guard);

        let entered = Arc::new(AtomicBool::new(false));
        let entered_clone = Arc::clone(&entered);
        let waiter = tokio::spawn(async move {
            let _second = lock_version_scrape(version_id).await;
            entered_clone.store(true, Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        assert!(
            !entered.load(Ordering::SeqCst),
            "concurrent lock_version_scrape for same version_id must wait"
        );

        drop(guard);
        waiter.await.unwrap();
        assert!(entered.load(Ordering::SeqCst));
    }
}
