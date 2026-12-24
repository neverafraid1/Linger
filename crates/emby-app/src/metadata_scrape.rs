//! One execution path for scans, resumed work, catch-up and manual identification.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use emby_core::concurrency::{KeyedAsyncLocks, until_cancelled};
use emby_core::error::{AppError, AppResult};
use emby_core::state::AppState;
use emby_db::repo::{items, scrape_tracking};
use emby_metadata::scraper::{ScrapeOptions, ScrapeOutcome, ScrapeSource, scrape_item_full};
use tokio::sync::watch;

// Serialize an automatic attempt with a manual one for the same version,
// including the final queue acknowledgement, without holding a DB connection.
static VERSION_LOCKS: LazyLock<KeyedAsyncLocks<i64>> = LazyLock::new(KeyedAsyncLocks::default);

pub enum ScrapeMode {
    Queued,
    CatchUp,
    Manual,
}

pub struct ScrapeRequest<'a> {
    pub item_id: i64,
    pub name: &'a str,
    pub year: Option<i32>,
    pub item_type: &'a str,
    pub sources: &'a [ScrapeSource<'a>],
    pub media_path: Option<&'a Path>,
    pub nfo_path: Option<&'a Path>,
    pub image_paths: &'a [PathBuf],
    pub language: &'a str,
    pub proxy_url: Option<&'a str>,
    pub options: &'a ScrapeOptions,
}

impl ScrapeRequest<'_> {
    async fn eligible(&self, state: &AppState, mode: ScrapeMode) -> AppResult<bool> {
        match mode {
            ScrapeMode::Manual => Ok(true),
            ScrapeMode::Queued => {
                scrape_tracking::scrape_queue_item_due(&state.db, self.item_id).await
            }
            ScrapeMode::CatchUp => {
                let Some(id) = items::entity_id_for_version(&state.db, self.item_id).await? else {
                    return Ok(false);
                };
                Ok(!scrape_tracking::is_scrape_in_backoff(&state.db, id).await?)
            }
        }
    }

    pub async fn manual(self, state: &AppState) -> AppResult<()> {
        let shutdown = state.subscribe_job_shutdown();
        self.run(state, ScrapeMode::Manual, Some(&shutdown))
            .await?
            .map(|_| ())
            .ok_or_else(|| AppError::ServiceUnavailable("Metadata refresh cancelled".into()))
    }

    pub async fn run(
        self,
        state: &AppState,
        mode: ScrapeMode,
        cancel: Option<&watch::Receiver<bool>>,
    ) -> AppResult<Option<ScrapeOutcome>> {
        let shutdown;
        let cancel = match cancel {
            Some(rx) => Some(rx),
            None => {
                shutdown = state.subscribe_job_shutdown();
                Some(&shutdown)
            }
        };
        let lock = VERSION_LOCKS.lock_for(self.item_id);
        let Some(_guard) = until_cancelled(cancel, lock.lock()).await else {
            return Ok(None);
        };
        let Some(_permit) = until_cancelled(cancel, state.metadata_scrape_gate.acquire()).await
        else {
            return Ok(None);
        };
        if !self.eligible(state, mode).await? {
            return Ok(None);
        }
        let attempt = scrape_item_full(
            &state.db,
            self.item_id,
            self.name,
            self.year,
            self.item_type,
            self.sources,
            self.media_path,
            self.nfo_path,
            self.image_paths,
            &state.config.cache_dir,
            Some(self.language),
            self.proxy_url,
            self.options,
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
            self.item_id,
            &outcome,
            self.options.replace_images,
        )
        .await;
        Ok(Some(outcome))
    }
}
