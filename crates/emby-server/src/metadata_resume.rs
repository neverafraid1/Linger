//! Replay interrupted scans and deferred scrapes, one bounded page at a time.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use emby_app::metadata_scrape::{ScrapeMode, ScrapeRequest};
use emby_core::concurrency::KeyedAsyncLocks;
use emby_core::error::AppResult;
use emby_core::library_options::effective_library_options;
use emby_core::state::{AppState, RuntimeConfig};
use emby_db::models::ScrapeQueueItem;
use emby_db::repo::{items, libraries, scrape_tracking};
use emby_metadata::scraper::{ProviderBundle, ScrapeOutcome};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at};
use tracing::warn;

use crate::metadata_queue::scrape_options_for_item;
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

pub(crate) async fn metadata_scrape_resume_worker(
    state: AppState,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut cancelled = state.subscribe_job_shutdown();
    let mut timer = interval_at(
        Instant::now() + Duration::from_secs(10),
        Duration::from_secs(60),
    );
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let cancel = cancelled.clone();
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = wait_for_shutdown(&mut cancelled) => break,
            result = async {
                timer.tick().await;
                drain_due(&state, &cancel).await
            } => {
                if let Err(error) = result {
                    warn!(%error, "Could not resume pending metadata scrapes");
                }
            }
        }
    }
}

async fn drain_due(state: &AppState, cancel: &watch::Receiver<bool>) -> AppResult<()> {
    let mut busy = Vec::new();
    loop {
        let due =
            scrape_tracking::list_due_scrapes_excluding_libraries(&state.db, 64, &busy).await?;
        if due.is_empty() {
            return Ok(());
        }
        let mut batches = HashMap::<i64, Vec<ScrapeQueueItem>>::new();
        for item in due {
            batches.entry(item.library_id).or_default().push(item);
        }
        for (library_id, batch) in batches {
            if !resume_library(state, library_id, batch, cancel).await? {
                busy.push(library_id);
            }
        }
    }
}

async fn resume_library(
    state: &AppState,
    library_id: i64,
    mut batch: Vec<ScrapeQueueItem>,
    cancel: &watch::Receiver<bool>,
) -> AppResult<bool> {
    let Some(lib) = libraries::get_by_id(&state.db, library_id).await? else {
        return Ok(false);
    };
    let options = effective_library_options(&lib.options, &lib.r#type);
    let rt = state.runtime_config.read().await.clone();
    let (language, providers) = scan_providers(state, &rt, &options, cancel.clone());
    let sources = providers.scrape_sources();
    let lock = LIBRARY_SCRAPES.lock_for(library_id);
    let mut changed = false;
    let mut finished = true;
    batch.sort_by_key(|item| match item.item_type.as_str() {
        "Series" => 0,
        "Season" => 1,
        _ => 2,
    });
    for item in batch {
        let Ok(_guard) = lock.try_lock() else {
            finished = false;
            break;
        };
        let mut opts = scrape_options_for_item(&options, &item.item_type);
        opts.library_name = Some(lib.name.clone());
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
            language: &language,
            proxy_url: rt.http_proxy.as_deref(),
            options: &opts,
        };
        match request.run(state, ScrapeMode::Queued, Some(cancel)).await {
            Ok(Some(ScrapeOutcome::Updated { .. } | ScrapeOutcome::ReusedExisting)) => {
                changed = true;
            }
            Ok(_) => {}
            Err(error) => {
                // A storage failure can leave the row due. Stop this cycle
                // instead of picking it up again immediately.
                if scrape_tracking::scrape_queue_item_due(&state.db, item.item_id).await? {
                    return Err(error);
                }
                warn!(item_id = item.item_id, %error, "Resumed scrape failed");
            }
        }
    }
    if changed {
        state.invalidate_media_read_cache().await;
        items::refresh_library_item_counts(&state.db, library_id).await?;
    }
    Ok(finished)
}
