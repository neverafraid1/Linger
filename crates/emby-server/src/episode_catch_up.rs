//! Incremental catch-up metadata refresh for recently aired or added episodes.
//!
//! Newly released episodes often arrive before TMDB/TVDB contributors publish
//! localized titles, overviews, or episode stills. This scheduled task scans
//! recent, unlocked episodes in TV libraries using keyset pagination so large
//! libraries with >1,000 complete episodes never starve older incomplete ones,
//! and refreshes only missing/placeholder fields using the process-wide
//! metadata scraping gate.

use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::{Result, bail};
use emby_core::state::AppState;
use emby_db::repo::{
    items::{CatchUpEpisodeRow, list_recent_episodes_for_catch_up_page},
    libraries, tasks,
};
use emby_metadata::scraper::{
    ProviderBundle, ScrapeOptions, ScrapeOutcome, is_placeholder_episode_title, scrape_item_full,
};
use futures_util::{StreamExt, stream};
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::mount_guard::library_option_bool;
use crate::workers::ProgressThrottle;

const PAGE_SIZE: i64 = 500;
const MAX_WORK_ITEMS_PER_LIBRARY: usize = 1_000;

/// Decide whether a recent episode candidate needs a catch-up metadata refresh.
pub fn episode_needs_catch_up_refresh(
    row: &CatchUpEpisodeRow,
    preferred_lang: &str,
    needs_primary_image: bool,
    refresh_non_chinese_titles: bool,
) -> bool {
    let missing_overview = row
        .overview
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty();
    if missing_overview {
        return true;
    }

    if needs_primary_image {
        let has_primary = row
            .image_tags
            .get("Primary")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|tag| !tag.is_empty());
        if !has_primary {
            return true;
        }
    }

    if is_placeholder_episode_title(&row.name) {
        return true;
    }

    if refresh_non_chinese_titles
        && preferred_lang.to_ascii_lowercase().starts_with("zh")
        && !emby_core::chinese::contains_hanzi(&row.name)
    {
        return true;
    }

    false
}

struct CatchUpWorkItem {
    row: CatchUpEpisodeRow,
    providers: ProviderBundle,
    lang: String,
    scrape_opts: ScrapeOptions,
}

/// Run the built-in `RefreshRecentEpisodes` task across enabled TV libraries.
pub async fn refresh_recent_episodes(state: &AppState, task_key: &str) -> Result<()> {
    let (cancel_rx, _cancel_guard) = state.register_task_cancellation(task_key);
    if tasks::is_cancelling(&state.db, task_key).await? {
        return Ok(());
    }

    let rt = state.runtime_config.read().await.clone();
    let enhancements = rt.enhancements.clone().sanitized();
    let lookback_days = i32::try_from(enhancements.episode_catch_up_lookback_days).unwrap_or(14);
    let refresh_non_chinese = enhancements.episode_catch_up_refresh_non_chinese_titles;
    let concurrency = enhancements.metadata_scrape_concurrency.clamp(1, 16);
    let proxy_url = rt.http_proxy.clone();
    let default_lang = rt
        .preferred_metadata_language
        .clone()
        .unwrap_or_else(|| "zh-CN".into());
    let default_country = rt.effective_metadata_country().to_string();

    let all_libraries = libraries::get_all(&state.db).await?;
    let mut work: Vec<CatchUpWorkItem> = Vec::new();
    let mut inspected = 0usize;

    for lib in all_libraries {
        if *cancel_rx.borrow() {
            return Ok(());
        }
        if !lib.r#type.eq_ignore_ascii_case("tvshows") {
            continue;
        }
        let options = &lib.options;
        if !library_option_bool(options, "LinlangRefreshMetadataDuringLibraryScan", true) {
            continue;
        }

        let lang = options
            .get("PreferredMetadataLanguage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_lang.clone());
        let country = options
            .get("MetadataCountryCode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_ascii_uppercase())
            .unwrap_or_else(|| default_country.clone());

        let providers = ProviderBundle::from_app_state(state, &rt, &lang, &country)
            .with_cancellation(cancel_rx.clone());
        if providers.scrape_sources().is_empty() {
            debug!(
                library = %lib.name,
                "Skipping catch-up refresh: no metadata providers configured"
            );
            continue;
        }

        let mut scrape_opts = ScrapeOptions::from_library_options(options, "Episode");
        scrape_opts.library_name = Some(lib.name.clone());
        // Ignore stale local placeholder NFOs so newly published remote translations
        // and stills can fill missing day-1 metadata, while fill_missing_only
        // protects existing non-empty fields and never overwrites user NFOs on disk.
        scrape_opts.read_local_metadata = false;
        scrape_opts.save_local_metadata = false;
        scrape_opts.fill_missing_only = true;
        scrape_opts.refresh_non_chinese_title =
            refresh_non_chinese && lang.to_ascii_lowercase().starts_with("zh");

        inspected += collect_library_catch_up_work(
            state,
            lib.id,
            lookback_days,
            &lang,
            refresh_non_chinese,
            &providers,
            &scrape_opts,
            &cancel_rx,
            &mut work,
        )
        .await?;
    }

    if *cancel_rx.borrow() {
        return Ok(());
    }
    let total = work.len();
    if total == 0 {
        info!(
            inspected,
            lookback_days, "Catch-up episode refresh found no incomplete recent episodes"
        );
        tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
        return Ok(());
    }

    info!(
        inspected,
        pending = total,
        lookback_days,
        concurrency,
        "Starting catch-up episode metadata refresh"
    );

    refresh_queued_episodes(
        state,
        task_key,
        work,
        inspected,
        concurrency,
        proxy_url,
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn collect_library_catch_up_work(
    state: &AppState,
    library_id: i64,
    lookback_days: i32,
    lang: &str,
    refresh_non_chinese: bool,
    providers: &ProviderBundle,
    scrape_opts: &ScrapeOptions,
    cancel_rx: &tokio::sync::watch::Receiver<bool>,
    work: &mut Vec<CatchUpWorkItem>,
) -> Result<usize> {
    let needs_primary_image = scrape_opts.image_limit("Primary") > 0;
    let mut inspected = 0usize;
    let mut cursor = None;
    let mut library_queued = 0usize;
    while library_queued < MAX_WORK_ITEMS_PER_LIBRARY {
        if *cancel_rx.borrow() {
            break;
        }
        let page = list_recent_episodes_for_catch_up_page(
            &state.db,
            library_id,
            lookback_days,
            cursor,
            PAGE_SIZE,
        )
        .await?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        inspected += page_len;
        cursor = page.last().map(|row| (row.date_created, row.id));

        for row in page {
            if library_queued >= MAX_WORK_ITEMS_PER_LIBRARY {
                break;
            }
            if episode_needs_catch_up_refresh(&row, lang, needs_primary_image, refresh_non_chinese)
            {
                work.push(CatchUpWorkItem {
                    row,
                    providers: providers.clone(),
                    lang: lang.to_owned(),
                    scrape_opts: scrape_opts.clone(),
                });
                library_queued += 1;
            }
        }
        if (page_len as i64) < PAGE_SIZE {
            break;
        }
    }
    Ok(inspected)
}

async fn refresh_queued_episodes(
    state: &AppState,
    task_key: &str,
    work: Vec<CatchUpWorkItem>,
    inspected: usize,
    concurrency: usize,
    proxy_url: Option<String>,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if *cancel_rx.borrow() {
        return Ok(());
    }
    let total = work.len();
    let completed = Arc::new(AtomicUsize::new(0));
    let updated = Arc::new(AtomicUsize::new(0));
    let no_match = Arc::new(AtomicUsize::new(0));
    let skipped_locked = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let progress_throttle = ProgressThrottle::new();
    let pool = state.db.clone();
    let cache_dir = state.config.cache_dir.clone();
    let scrape_gate = Arc::clone(&state.metadata_scrape_gate);

    stream::iter(work)
        .map(|item| {
            let pool = pool.clone();
            let cache_dir = cache_dir.clone();
            let proxy_url = proxy_url.clone();
            let cancel_rx = cancel_rx.clone();
            let scrape_gate = Arc::clone(&scrape_gate);
            let completed = Arc::clone(&completed);
            let updated = Arc::clone(&updated);
            let no_match = Arc::clone(&no_match);
            let skipped_locked = Arc::clone(&skipped_locked);
            let failed = Arc::clone(&failed);
            let progress_throttle = &progress_throttle;
            let task_key = task_key.to_string();
            async move {
                if *cancel_rx.borrow() {
                    return;
                }
                let sources = item.providers.scrape_sources();
                if sources.is_empty() {
                    return;
                }
                let Some(_scrape_permit) = emby_core::concurrency::until_cancelled(
                    Some(&cancel_rx),
                    scrape_gate.acquire(),
                )
                .await
                else {
                    return;
                };
                let media_path = item.row.path.as_deref().map(PathBuf::from);
                match scrape_item_full(
                    &pool,
                    item.row.id,
                    &item.row.name,
                    item.row.production_year,
                    "Episode",
                    &sources,
                    media_path.as_deref(),
                    None,
                    &[],
                    &cache_dir,
                    Some(&item.lang),
                    proxy_url.as_deref(),
                    &item.scrape_opts,
                )
                .await
                {
                    Ok(outcome @ ScrapeOutcome::Updated { .. }) => {
                        emby_app::posterizarr::dispatcher::emit_for_outcome(
                            state,
                            item.row.id,
                            &outcome,
                            false,
                        )
                        .await;
                        updated.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ScrapeOutcome::NoMatch) => {
                        no_match.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(ScrapeOutcome::ReusedExisting | ScrapeOutcome::SkippedLocked) => {
                        skipped_locked.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            item_id = %item.row.id,
                            name = %item.row.name,
                            %error,
                            "Catch-up episode scrape failed"
                        );
                    }
                }
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                let pct = (((done as f64 / total as f64) * 100.0).min(100.0)) as f32;
                if progress_throttle.should_report(pct, done == total)
                    && let Err(error) = tasks::set_progress_by_key(&pool, &task_key, pct).await
                {
                    warn!(task_key = %task_key, %error, "Failed to update catch-up task progress");
                }
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;

    let updated_count = updated.load(Ordering::Relaxed);
    let no_match_count = no_match.load(Ordering::Relaxed);
    let skipped_locked_count = skipped_locked.load(Ordering::Relaxed);
    let failed_count = failed.load(Ordering::Relaxed);
    if updated_count > 0 {
        state.invalidate_media_read_cache().await;
    }
    info!(
        inspected,
        pending = total,
        updated = updated_count,
        no_match = no_match_count,
        skipped_locked = skipped_locked_count,
        failed = failed_count,
        "Catch-up episode metadata refresh complete"
    );
    if *cancel_rx.borrow() {
        return Ok(());
    }
    if failed_count > 0 && updated_count == 0 && no_match_count == 0 {
        bail!("Catch-up episode refresh failed for all {failed_count} attempted episodes");
    }
    tasks::set_progress_by_key(&state.db, task_key, 100.0).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn sample_episode(name: &str, overview: Option<&str>, has_primary: bool) -> CatchUpEpisodeRow {
        CatchUpEpisodeRow {
            id: 100,
            name: name.into(),
            overview: overview.map(str::to_string),
            image_tags: if has_primary {
                json!({ "Primary": "tag123" })
            } else {
                json!({})
            },
            production_year: Some(2026),
            index_number: Some(5),
            path: Some("/media/tv/Show/S01E05.mkv".into()),
            date_created: Utc::now(),
        }
    }

    #[test]
    fn recognizes_placeholder_episode_titles() {
        for placeholder in [
            "",
            "   ",
            "5",
            "05",
            "第 5 集",
            "第05集",
            "第12话",
            "第3話",
            "Episode 5",
            "EP.05",
            "Ep 12",
            "E05",
            "S01E05",
        ] {
            assert!(
                is_placeholder_episode_title(placeholder),
                "expected '{placeholder}' to be detected as placeholder"
            );
        }

        for real_title in [
            "那美克星的决战",
            "The Boys Are Back",
            "第101次求婚",
            "Episode Zero: Origins",
        ] {
            assert!(
                !is_placeholder_episode_title(real_title),
                "expected '{real_title}' NOT to be treated as placeholder"
            );
        }
    }

    #[test]
    fn catch_up_predicate_targets_only_incomplete_or_untranslated_episodes() {
        let complete_zh = sample_episode("那美克星的决战", Some("弗利萨现身。"), true);
        assert!(!episode_needs_catch_up_refresh(
            &complete_zh,
            "zh-CN",
            true,
            true
        ));

        let missing_overview = sample_episode("那美克星的决战", Some("   "), true);
        assert!(episode_needs_catch_up_refresh(
            &missing_overview,
            "zh-CN",
            true,
            true
        ));

        let missing_thumb = sample_episode("那美克星的决战", Some("有简介"), false);
        assert!(episode_needs_catch_up_refresh(
            &missing_thumb,
            "zh-CN",
            true,
            true
        ));
        assert!(!episode_needs_catch_up_refresh(
            &missing_thumb,
            "zh-CN",
            false,
            true
        ));

        let placeholder = sample_episode("第 5 集", Some("有简介"), true);
        assert!(episode_needs_catch_up_refresh(
            &placeholder,
            "zh-CN",
            true,
            true
        ));

        let english_title = sample_episode("The Name of the Game", Some("有简介"), true);
        assert!(episode_needs_catch_up_refresh(
            &english_title,
            "zh-CN",
            true,
            true
        ));
        assert!(!episode_needs_catch_up_refresh(
            &english_title,
            "zh-CN",
            true,
            false
        ));
        assert!(!episode_needs_catch_up_refresh(
            &english_title,
            "en-US",
            true,
            true
        ));
    }
}
