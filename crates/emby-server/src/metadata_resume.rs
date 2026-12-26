//! Replay interrupted scans and deferred scrapes, one bounded page at a time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use emby_app::metadata_scrape::{ScrapeMode, ScrapeRequest};
use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::AppResult;
use emby_core::library_options::effective_library_options;
use emby_core::state::{AppState, RuntimeConfig};
use emby_db::models::{LibraryRow, ScrapeQueueItem};
use emby_db::repo::{items, libraries, scrape_tracking};
use emby_metadata::scraper::{ProviderBundle, ScrapeOutcome};
use serde_json::Value;
use tokio::sync::watch;
use tracing::warn;

use crate::workers::wait_for_shutdown;

// Separate from discovery locks: live scans own their queue during enrichment,
// while replay yields between items so it cannot block a scan for a whole page.
pub(crate) static LIBRARY_SCRAPES: LazyLock<KeyedAsyncLocks<i64>> =
    LazyLock::new(KeyedAsyncLocks::default);

pub(crate) fn scan_providers(
    state: &AppState,
    rt: &RuntimeConfig,
    opts: &Value,
    cancel: watch::Receiver<bool>,
) -> (String, ProviderBundle) {
    let language = opts
        .get("PreferredMetadataLanguage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(rt.preferred_metadata_language.as_deref())
        .unwrap_or("zh-CN");
    let country = opts
        .get("MetadataCountryCode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase)
        .unwrap_or_else(|| rt.effective_metadata_country().to_string());
    let providers =
        ProviderBundle::from_app_state(state, rt, language, &country).with_cancellation(cancel);
    (language.to_owned(), providers)
}

fn compute_scrape_resume_wait(
    delay_secs: f64,
    due_floor: Duration,
    max_sleep: Duration,
) -> Duration {
    if !delay_secs.is_finite() || delay_secs <= 0.0 {
        // A due row remained in the queue (for example, its library is busy
        // with a live scan). Sleep briefly instead of spinning tightly.
        due_floor
    } else {
        Duration::from_secs_f64(delay_secs.clamp(1.0, max_sleep.as_secs_f64()))
    }
}

/// Waits until a scrape-queue notification, optional delay, or shutdown.
/// Returns `true` when the worker should exit.
async fn wait_for_resume_trigger(
    shutdown_rx: &mut watch::Receiver<bool>,
    cancelled: &mut watch::Receiver<bool>,
    notified: impl std::future::Future<Output = ()>,
    timeout: Option<Duration>,
) -> bool {
    match timeout {
        Some(delay) => tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => true,
            _ = wait_for_shutdown(cancelled) => true,
            _ = notified => false,
            _ = tokio::time::sleep(delay) => false,
        },
        None => tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => true,
            _ = wait_for_shutdown(cancelled) => true,
            _ = notified => false,
        },
    }
}

async fn resolve_next_scrape_wait(
    state: &AppState,
    shutdown_rx: &mut watch::Receiver<bool>,
    cancelled: &mut watch::Receiver<bool>,
    busy_retry_floor: Duration,
    max_schedule_sleep: Duration,
    error_retry_delay: Duration,
) -> Option<Option<Duration>> {
    let next_due = tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => return None,
        _ = wait_for_shutdown(cancelled) => return None,
        delay = scrape_tracking::next_due_delay_secs(&state.db) => delay,
    };
    let sleep_timeout = match next_due {
        Ok(None) => None,
        Ok(Some(delay_secs)) => Some(compute_scrape_resume_wait(
            delay_secs,
            busy_retry_floor,
            max_schedule_sleep,
        )),
        Err(error) => {
            warn!(%error, "Cannot determine next metadata scrape retry time");
            Some(error_retry_delay)
        }
    };
    Some(sleep_timeout)
}

fn should_stop_resume(cancel: &watch::Receiver<bool>, shutdown_rx: &watch::Receiver<bool>) -> bool {
    *cancel.borrow() || *shutdown_rx.borrow()
}

pub(crate) async fn metadata_scrape_resume_worker(
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    const INITIAL_BOOT_DELAY: Duration = Duration::from_secs(10);
    const BUSY_RETRY_FLOOR: Duration = Duration::from_secs(5);
    const MAX_SCHEDULE_SLEEP: Duration = Duration::from_secs(3_600);
    const ERROR_RETRY_DELAY: Duration = Duration::from_secs(60);

    let mut cancelled = state.subscribe_job_shutdown();
    if wait_for_resume_trigger(
        &mut shutdown_rx,
        &mut cancelled,
        std::future::pending::<()>(),
        Some(INITIAL_BOOT_DELAY),
    )
    .await
    {
        return;
    }

    let cancel = cancelled.clone();
    loop {
        if should_stop_resume(&cancel, &shutdown_rx) {
            break;
        }
        // Enable the wakeup listener before querying PostgreSQL so rows
        // enqueued concurrently with `drain_due` cannot miss a notification.
        let notified = state.scrape_queue_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let drain_result = drain_due(&state, &cancel, &shutdown_rx).await;
        if should_stop_resume(&cancel, &shutdown_rx) {
            if let Err(error) = drain_result {
                warn!(%error, "Could not finish flushing pending metadata scrapes during shutdown");
            }
            break;
        }
        let sleep_timeout = if let Err(error) = drain_result {
            warn!(%error, "Could not resume pending metadata scrapes");
            Some(ERROR_RETRY_DELAY)
        } else {
            let Some(timeout) = resolve_next_scrape_wait(
                &state,
                &mut shutdown_rx,
                &mut cancelled,
                BUSY_RETRY_FLOOR,
                MAX_SCHEDULE_SLEEP,
                ERROR_RETRY_DELAY,
            )
            .await
            else {
                break;
            };
            timeout
        };
        if wait_for_resume_trigger(&mut shutdown_rx, &mut cancelled, notified, sleep_timeout).await
        {
            break;
        }
    }
}

const RESUME_CACHE_FLUSH_INTERVAL: Duration = Duration::from_secs(15);

struct LibraryResumeContext {
    lib: LibraryRow,
    options: Value,
    language: String,
    providers: ProviderBundle,
}

async fn flush_dirty_resume_libraries(
    state: &AppState,
    dirty_libraries: &mut HashSet<i64>,
) -> AppResult<()> {
    if dirty_libraries.is_empty() {
        return Ok(());
    }
    let mut library_ids: Vec<i64> = dirty_libraries.drain().collect();
    library_ids.sort_unstable();
    state.invalidate_media_read_cache().await;
    let mut first_error = None;
    for library_id in library_ids {
        if let Err(error) = items::refresh_library_item_counts(&state.db, library_id).await
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(())
}

async fn load_or_build_resume_context<'a>(
    state: &AppState,
    rt: &RuntimeConfig,
    cancel: &watch::Receiver<bool>,
    contexts: &'a mut HashMap<i64, Option<LibraryResumeContext>>,
    library_id: i64,
) -> AppResult<Option<&'a LibraryResumeContext>> {
    match contexts.entry(library_id) {
        std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut().as_ref()),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let built = match libraries::get_by_id(&state.db, library_id).await? {
                Some(lib) => {
                    let options = effective_library_options(&lib.options, &lib.r#type);
                    let (language, providers) = scan_providers(state, rt, &options, cancel.clone());
                    Some(LibraryResumeContext {
                        lib,
                        options,
                        language,
                        providers,
                    })
                }
                None => None,
            };
            Ok(entry.insert(built).as_ref())
        }
    }
}

async fn drain_due(
    state: &AppState,
    cancel: &watch::Receiver<bool>,
    shutdown_rx: &watch::Receiver<bool>,
) -> AppResult<()> {
    let rt = state.runtime_config.read().await.clone();
    let mut contexts = HashMap::<i64, Option<LibraryResumeContext>>::new();
    let mut dirty_libraries = HashSet::<i64>::new();
    let mut last_flush = Instant::now();
    let mut busy = Vec::new();
    let outcome = drain_due_batches(
        state,
        &rt,
        cancel,
        shutdown_rx,
        &mut contexts,
        &mut dirty_libraries,
        &mut last_flush,
        &mut busy,
    )
    .await;
    let flush_result = flush_dirty_resume_libraries(state, &mut dirty_libraries).await;
    outcome.and(flush_result)
}

#[allow(clippy::too_many_arguments)]
async fn drain_due_batches(
    state: &AppState,
    rt: &RuntimeConfig,
    cancel: &watch::Receiver<bool>,
    shutdown_rx: &watch::Receiver<bool>,
    contexts: &mut HashMap<i64, Option<LibraryResumeContext>>,
    dirty_libraries: &mut HashSet<i64>,
    last_flush: &mut Instant,
    busy: &mut Vec<i64>,
) -> AppResult<()> {
    loop {
        if should_stop_resume(cancel, shutdown_rx) {
            break;
        }
        let due =
            scrape_tracking::list_due_scrapes_excluding_libraries(&state.db, 64, busy).await?;
        if due.is_empty() {
            break;
        }
        let mut batches = HashMap::<i64, Vec<ScrapeQueueItem>>::new();
        for item in due {
            batches.entry(item.library_id).or_default().push(item);
        }
        for (library_id, batch) in batches {
            if should_stop_resume(cancel, shutdown_rx) {
                return Ok(());
            }
            let Some(ctx) =
                load_or_build_resume_context(state, rt, cancel, contexts, library_id).await?
            else {
                busy.push(library_id);
                continue;
            };
            match resume_library(state, ctx, rt, batch, cancel, shutdown_rx).await {
                Ok((finished, changed)) => {
                    if changed {
                        dirty_libraries.insert(library_id);
                    }
                    if !finished {
                        busy.push(library_id);
                    }
                }
                Err((changed_before_err, error)) => {
                    if changed_before_err {
                        dirty_libraries.insert(library_id);
                    }
                    return Err(error);
                }
            }
        }
        if !dirty_libraries.is_empty()
            && !should_stop_resume(cancel, shutdown_rx)
            && last_flush.elapsed() >= RESUME_CACHE_FLUSH_INTERVAL
        {
            flush_dirty_resume_libraries(state, dirty_libraries).await?;
            *last_flush = Instant::now();
        }
    }
    Ok(())
}

async fn resume_library(
    state: &AppState,
    ctx: &LibraryResumeContext,
    rt: &RuntimeConfig,
    mut batch: Vec<ScrapeQueueItem>,
    cancel: &watch::Receiver<bool>,
    shutdown_rx: &watch::Receiver<bool>,
) -> Result<(bool, bool), (bool, emby_core::error::AppError)> {
    let sources = ctx.providers.scrape_sources();
    let lock = LIBRARY_SCRAPES.lock_for(ctx.lib.id);
    let mut changed = false;
    let mut finished = true;
    batch.sort_by_key(|item| match item.item_type.as_str() {
        "Series" => 0,
        "Season" => 1,
        _ => 2,
    });
    for item in batch {
        if should_stop_resume(cancel, shutdown_rx) {
            break;
        }
        let Ok(_guard) = lock.try_lock() else {
            finished = false;
            break;
        };
        let mut opts = emby_metadata::scraper::ScrapeOptions::from_library_options(
            &ctx.options,
            &item.item_type,
        );
        opts.library_name = Some(ctx.lib.name.clone());
        opts.force_title_search = item.force_title_search;
        opts.reuse_existing_canonical = true;
        let images: Vec<_> = item.image_paths.iter().map(PathBuf::from).collect();
        let request = ScrapeRequest {
            item_id: item.item_id,
            name: &item.name,
            year: item.production_year,
            item_type: &item.item_type,
            sources: &sources,
            media_path: item.media_path.as_deref().map(Path::new),
            nfo_path: item.nfo_path.as_deref().map(Path::new),
            image_paths: &images,
            language: &ctx.language,
            proxy_url: rt.http_proxy.as_deref(),
            options: &opts,
        };
        match emby_app::metadata_scrape::run(request, state, ScrapeMode::Queued, Some(cancel)).await
        {
            Ok(Some(outcome @ (ScrapeOutcome::Updated { .. } | ScrapeOutcome::ReusedExisting))) => {
                changed = true;
                if matches!(outcome, ScrapeOutcome::Updated { .. })
                    && matches!(item.item_type.as_str(), "Movie" | "Episode")
                    && !state.is_library_import_active(ctx.lib.id)
                {
                    state.emit_scrobble_library_items(ctx.lib.id, vec![item.item_id]);
                }
            }
            Ok(_) => {}
            Err(error) => {
                // A storage failure can leave the row due. Stop this cycle
                // instead of picking it up again immediately.
                match scrape_tracking::scrape_queue_item_due(&state.db, item.item_id).await {
                    Ok(true) => return Err((changed, error)),
                    Ok(false) => warn!(item_id = item.item_id, %error, "Resumed scrape failed"),
                    Err(db_err) => return Err((changed, db_err)),
                }
            }
        }
    }
    Ok((finished, changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_stop_resume_reacts_to_either_job_cancel_or_worker_shutdown() {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        assert!(!should_stop_resume(&cancel_rx, &shutdown_rx));

        shutdown_tx.send_replace(true);
        assert!(should_stop_resume(&cancel_rx, &shutdown_rx));

        shutdown_tx.send_replace(false);
        cancel_tx.send_replace(true);
        assert!(should_stop_resume(&cancel_rx, &shutdown_rx));
    }
}
