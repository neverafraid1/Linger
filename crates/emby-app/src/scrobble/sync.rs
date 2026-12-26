//! Bidirectional Pull / Push synchronization engine for Trakt & DuckLog.
//!
//! Guarantees:
//! - Respects `UserAccessContext` (visible libraries, excluded libraries,
//!   parental rating limit, tag visibility policy) for the target user.
//! - Uses explicit pagination (including `extended=progress` on Trakt
//!   `/sync/watched/shows`) and aborts reverse-unmark / push-diff on any
//!   incomplete snapshot.
//! - Preserves per-item `last_watched_at` and newer local rewatch resume
//!   positions via conditional UPSERTs.
//! - Advances only the `last_activities` / `ETag` entries for categories that
//!   actually succeeded, and omits `If-None-Match` on `force_full = true` and
//!   on Push Diff reads.

use chrono::{DateTime, Utc};
use emby_core::{concurrency::InflightGuard, state::AppState};
use emby_db::models::UserScrobbleAccountRow;
use emby_db::repo::scrobble::{
    RemoteResumeUpdate, RemoteUnwatchedUpdate, SyncableEpisodeRow, SyncableMovieRow,
};
pub use emby_dto::admin::{
    ScrobbleExportReport as ExportSyncReport, ScrobbleImportReport as ImportSyncReport,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::history::build_history_payload_chunks;
use super::matching::*;
use super::provider::{ExternalMediaIds, ScrobbleProvider};
use super::state::ScrobbleState;
use crate::access::UserAccessContext;
use crate::scrobble::client::{
    ConditionalFetch, LastActivitiesSnapshot, RemotePlaybackItem, ScrobbleClientError,
    ScrobbleRequestContext, WatchedSnapshot, is_cancelled, load_enabled_account, sleep_cancellable,
};

const SYNC_RATE_WAIT_BUDGET: Duration = Duration::from_secs(60);
const PUSH_BATCH_CHUNK_SIZE: usize = 100;
const LIBRARY_SCAN_CLAIM_RETRIES: usize = 5;
const LIBRARY_SCAN_CLAIM_RETRY_WAIT: Duration = Duration::from_millis(200);

fn claim_sync(
    state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
) -> Result<InflightGuard<(Uuid, ScrobbleProvider)>, ScrobbleClientError> {
    state
        .sync_inflight
        .try_claim((user_id, provider))
        .ok_or_else(|| ScrobbleClientError::Upstream {
            status: Some(409),
            message: "该账号已有同步任务正在进行中，请稍候".into(),
        })
}

fn sync_request<'a>(
    state: &'a AppState,
    provider: ScrobbleProvider,
    account: &UserScrobbleAccountRow,
) -> ScrobbleRequestContext<'a> {
    ScrobbleRequestContext {
        state,
        user_id: account.user_id,
        provider,
        expected_binding_version: account.binding_version,
        rate_wait_budget: SYNC_RATE_WAIT_BUDGET,
    }
}

async fn sync_access(
    ctx: ScrobbleRequestContext<'_>,
    account: &UserScrobbleAccountRow,
) -> Result<UserAccessContext, ScrobbleClientError> {
    let mut access = UserAccessContext::load(ctx.state, ctx.user_id).await?;
    let excluded: HashSet<i64> = account.excluded_library_ids.iter().copied().collect();
    access
        .visible_library_ids
        .retain(|id| !excluded.contains(id));
    Ok(access)
}

/// Imports watched states and resume progress for one `(user_id, provider)`.
pub async fn import_user(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
    force_full: bool,
    mut cancel_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<ImportSyncReport, ScrobbleClientError> {
    let _inflight = claim_sync(scrobble_state, user_id, provider)?;
    let account = load_enabled_account(app_state, user_id, provider).await?;
    let ctx = sync_request(app_state, provider, &account);
    let binding_version = account.binding_version;

    if !account.import_watched_enabled && !account.import_playback_progress {
        return Ok(ImportSyncReport {
            skipped_unchanged: true,
            ..Default::default()
        });
    }

    if is_cancelled(cancel_rx.as_deref()) {
        return Err(ScrobbleClientError::Cancelled);
    }

    let access = sync_access(ctx, &account).await?;
    if access.visible_library_ids.is_empty() {
        return Ok(ImportSyncReport {
            skipped_unchanged: true,
            ..Default::default()
        });
    }

    let next_activities: Map<String, Value> = account
        .last_activities
        .as_object()
        .cloned()
        .unwrap_or_default();
    let next_etags: Map<String, Value> =
        account.last_etags.as_object().cloned().unwrap_or_default();
    let saved_etags_for_cond = (!force_full).then_some(next_etags.clone());

    // Always capture the current `last_activities` snapshot (even on
    // `force_full = true`) so every category that succeeds advances the
    // incremental cursor and avoids a redundant full re-fetch on the next sync.
    let remote_activities: Option<LastActivitiesSnapshot> = scrobble_state
        .client
        .get_last_activities(ctx, cancel_rx.as_deref_mut())
        .await?;

    let movies_watched_changed = account.import_watched_enabled
        && should_fetch_category(
            force_full,
            remote_activities
                .as_ref()
                .and_then(|a| a.movies_watched_at.as_deref()),
            saved_activity(&next_activities, "movies", "watched_at"),
        );
    let episodes_watched_changed = account.import_watched_enabled
        && should_fetch_category(
            force_full,
            remote_activities
                .as_ref()
                .and_then(|a| a.episodes_watched_at.as_deref()),
            saved_activity(&next_activities, "episodes", "watched_at"),
        );
    let movies_paused_changed = account.import_playback_progress
        && should_fetch_category(
            force_full,
            remote_activities
                .as_ref()
                .and_then(|a| a.movies_paused_at.as_deref()),
            saved_activity(&next_activities, "movies", "paused_at"),
        );
    let episodes_paused_changed = account.import_playback_progress
        && should_fetch_category(
            force_full,
            remote_activities
                .as_ref()
                .and_then(|a| a.episodes_paused_at.as_deref()),
            saved_activity(&next_activities, "episodes", "paused_at"),
        );

    if !movies_watched_changed
        && !episodes_watched_changed
        && !movies_paused_changed
        && !episodes_paused_changed
    {
        emby_db::repo::scrobble::update_sync_state(
            &app_state.db,
            user_id,
            provider.as_str(),
            binding_version,
            &Value::Object(next_activities),
            &Value::Object(next_etags),
            Utc::now(),
            None,
        )
        .await?;
        scrobble_state.push_log(
            user_id,
            provider,
            "sync.import",
            true,
            "远端活动时间未变化，已跳过拉取",
        );
        return Ok(ImportSyncReport {
            skipped_unchanged: true,
            ..Default::default()
        });
    }

    let local_movies = if movies_watched_changed || movies_paused_changed {
        emby_db::repo::scrobble::list_syncable_movies(
            &app_state.db,
            user_id,
            &access.visible_library_ids,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?
    } else {
        Vec::new()
    };

    let local_episodes = if episodes_watched_changed || episodes_paused_changed {
        emby_db::repo::scrobble::list_syncable_episodes(
            &app_state.db,
            user_id,
            &access.visible_library_ids,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?
    } else {
        Vec::new()
    };

    let mut run = ImportRun {
        ctx,
        scrobble_state,
        skip_unwatched_import: account.skip_unwatched_import,
        next_activities,
        next_etags,
        saved_etags: saved_etags_for_cond,
        watched_at_by_data_key: HashMap::new(),
        report: ImportSyncReport {
            skipped_unchanged: true,
            ..Default::default()
        },
    };
    let outcome = async {
        run.import_watched(
            &local_movies,
            &local_episodes,
            movies_watched_changed,
            episodes_watched_changed,
            remote_activities.as_ref(),
            cancel_rx.as_deref_mut(),
        )
        .await?;
        if movies_paused_changed {
            run.import_resume(
                "movies",
                remote_activities
                    .as_ref()
                    .and_then(|a| a.movies_paused_at.as_deref()),
                cancel_rx.as_deref_mut(),
                |items, watched| match_resume_movies(&local_movies, items, watched),
            )
            .await?;
        }
        if episodes_paused_changed {
            run.import_resume(
                "episodes",
                remote_activities
                    .as_ref()
                    .and_then(|a| a.episodes_paused_at.as_deref()),
                cancel_rx,
                |items, watched| match_resume_episodes(&local_episodes, items, watched),
            )
            .await?;
        }
        Ok::<_, ScrobbleClientError>(())
    }
    .await;

    let ImportRun {
        report,
        next_activities,
        next_etags,
        ..
    } = run;
    if report.movies_marked > 0
        || report.episodes_marked > 0
        || report.unmarked > 0
        || report.progress_updated > 0
    {
        app_state.invalidate_user_media_read_cache(user_id).await;
    }

    let error = match outcome {
        Err(err @ ScrobbleClientError::ReauthRequired(_)) => {
            scrobble_state
                .evict_account(user_id, provider, binding_version)
                .await;
            return Err(err);
        }
        Err(err @ ScrobbleClientError::StaleBinding)
        | Err(err @ ScrobbleClientError::AccountDisconnected) => return Err(err),
        Err(err) => Some(err),
        Ok(()) => None,
    };
    let message = error.as_ref().map(ToString::to_string);
    emby_db::repo::scrobble::update_sync_state(
        &app_state.db,
        user_id,
        provider.as_str(),
        binding_version,
        &Value::Object(next_activities),
        &Value::Object(next_etags),
        Utc::now(),
        message.as_deref(),
    )
    .await?;
    if let Some((err, message)) = error.zip(message) {
        scrobble_state.push_log(user_id, provider, "sync.import", false, message);
        return Err(err);
    }

    let summary = if report.skipped_unchanged {
        "远端内容无变化（304 Not Modified）".into()
    } else {
        format!(
            "导入已看电影 {} / 剧集 {}，续播进度 {}，取消已看 {}",
            report.movies_marked, report.episodes_marked, report.progress_updated, report.unmarked
        )
    };
    scrobble_state.push_log(user_id, provider, "sync.import", true, summary);
    Ok(report)
}

/// Only completed categories advance their cursors. Resume matching uses the
/// watched timestamps collected during this same import.
struct ImportRun<'a> {
    ctx: ScrobbleRequestContext<'a>,
    scrobble_state: &'a ScrobbleState,
    skip_unwatched_import: bool,
    next_activities: Map<String, Value>,
    next_etags: Map<String, Value>,
    saved_etags: Option<Map<String, Value>>,
    watched_at_by_data_key: HashMap<String, DateTime<Utc>>,
    report: ImportSyncReport,
}

struct WatchedCursor<'a> {
    section: &'static str,
    prefix: &'static str,
    activity: Option<&'a str>,
    etags: Option<Vec<(String, String)>>,
}

#[derive(Default)]
struct PendingWatched<'a> {
    cursors: Vec<WatchedCursor<'a>>,
    unwatched: Vec<RemoteUnwatchedUpdate>,
    incomplete: bool,
}

impl ImportRun<'_> {
    async fn import_watched(
        &mut self,
        local_movies: &[SyncableMovieRow],
        local_episodes: &[SyncableEpisodeRow],
        movies_watched_changed: bool,
        episodes_watched_changed: bool,
        remote_activities: Option<&LastActivitiesSnapshot>,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
    ) -> Result<(), ScrobbleClientError> {
        let ctx = self.ctx;
        let scrobble_state = self.scrobble_state;
        let mut pending = PendingWatched::default();
        if movies_watched_changed {
            let fetched = scrobble_state
                .client
                .get_watched_movies(ctx, self.saved_etags.as_ref(), cancel_rx.as_deref_mut())
                .await?;
            let cursor = WatchedCursor {
                section: "movies",
                prefix: "/sync/watched/movies?",
                activity: remote_activities.and_then(|a| a.movies_watched_at.as_deref()),
                etags: None,
            };
            self.report.movies_marked = self
                .stage_watched(
                    fetched,
                    cursor,
                    &mut pending,
                    cancel_rx.as_deref(),
                    |items, reverse| match_watched_movies(local_movies, items, reverse),
                )
                .await?;
        }
        if episodes_watched_changed {
            let fetched = scrobble_state
                .client
                .get_watched_shows(ctx, self.saved_etags.as_ref(), cancel_rx.as_deref_mut())
                .await?;
            let cursor = WatchedCursor {
                section: "episodes",
                prefix: "/sync/watched/shows?",
                activity: remote_activities.and_then(|a| a.episodes_watched_at.as_deref()),
                etags: None,
            };
            self.report.episodes_marked = self
                .stage_watched(
                    fetched,
                    cursor,
                    &mut pending,
                    cancel_rx.as_deref(),
                    |items, reverse| match_watched_episodes(local_episodes, items, reverse),
                )
                .await?;
        }

        // Only a complete set of requested snapshots can establish absence.
        // Until the guarded UPDATE commits, neither cursor nor ETags are visible
        // to the error path that persists partially completed imports.
        if is_cancelled(cancel_rx.as_deref()) {
            return Err(ScrobbleClientError::Cancelled);
        }
        if pending.incomplete && !self.skip_unwatched_import {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "已看记录不完整或存在重复条目，已跳过取消已看".into(),
            ));
        }
        self.report.unmarked = emby_db::repo::scrobble::apply_remote_unwatched_batch(
            &ctx.state.db,
            ctx.user_id,
            ctx.provider.as_str(),
            ctx.expected_binding_version,
            &pending.unwatched,
        )
        .await?;
        for cursor in pending.cursors {
            self.publish_watched_cursor(cursor);
        }
        Ok(())
    }

    async fn stage_watched<'a, T>(
        &mut self,
        fetched: ConditionalFetch<WatchedSnapshot<T>>,
        mut cursor: WatchedCursor<'a>,
        pending: &mut PendingWatched<'a>,
        cancel_rx: Option<&watch::Receiver<bool>>,
        match_items: impl FnOnce(&[T], bool) -> WatchedChanges,
    ) -> Result<usize, ScrobbleClientError> {
        if is_cancelled(cancel_rx) {
            return Err(ScrobbleClientError::Cancelled);
        }
        let ConditionalFetch::Data { items, etags } = fetched else {
            self.publish_watched_cursor(cursor);
            return Ok(0);
        };
        self.report.skipped_unchanged = false;
        let reverse = !self.skip_unwatched_import;
        let changes = match_items(&items.records, reverse && items.complete);
        let count = emby_db::repo::scrobble::apply_remote_watched_batch(
            &self.ctx.state.db,
            self.ctx.user_id,
            self.ctx.provider.as_str(),
            self.ctx.expected_binding_version,
            &changes.watched,
        )
        .await?;
        for update in changes.watched {
            if let Some(ts) = update.watched_at {
                self.watched_at_by_data_key
                    .insert(update.expected_user_data_key, ts);
            }
        }
        if !items.complete {
            pending.incomplete = true;
            return Ok(count);
        }
        cursor.etags = Some(etags);
        if reverse {
            pending.unwatched.extend(changes.unwatched);
            pending.cursors.push(cursor);
        } else {
            self.publish_watched_cursor(cursor);
        }
        Ok(count)
    }

    fn publish_watched_cursor(&mut self, cursor: WatchedCursor<'_>) {
        if let Some(etags) = cursor.etags {
            replace_etags_for_prefix(&mut self.next_etags, cursor.prefix, etags);
        }
        set_saved_activity(
            &mut self.next_activities,
            cursor.section,
            "watched_at",
            cursor.activity,
        );
    }

    async fn import_resume(
        &mut self,
        category: &str,
        remote_ts: Option<&str>,
        mut cancel_rx: Option<&mut watch::Receiver<bool>>,
        match_items: impl FnOnce(
            &[RemotePlaybackItem],
            &HashMap<String, DateTime<Utc>>,
        ) -> Vec<RemoteResumeUpdate>,
    ) -> Result<(), ScrobbleClientError> {
        let ctx = self.ctx;
        let fetched = self
            .scrobble_state
            .client
            .get_playback_items(
                ctx,
                category,
                self.saved_etags.as_ref(),
                cancel_rx.as_deref_mut(),
            )
            .await?;
        if is_cancelled(cancel_rx.as_deref()) {
            return Err(ScrobbleClientError::Cancelled);
        }
        if let ConditionalFetch::Data { items, etags } = fetched {
            self.report.skipped_unchanged = false;
            let updates = match_items(&items, &self.watched_at_by_data_key);
            self.report.progress_updated += emby_db::repo::scrobble::apply_remote_resume_batch(
                &ctx.state.db,
                ctx.user_id,
                ctx.provider.as_str(),
                ctx.expected_binding_version,
                &updates,
            )
            .await?;
            let prefix = format!("/sync/playback/{category}?");
            replace_etags_for_prefix(&mut self.next_etags, &prefix, etags);
        }
        set_saved_activity(&mut self.next_activities, category, "paused_at", remote_ts);
        Ok(())
    }
}

/// Exports missing local watched movies/episodes (and optional Trakt Collection)
/// to the remote provider via Diff + rate-limited 100-item chunks.
pub async fn export_user(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
    mut cancel_rx: Option<&mut watch::Receiver<bool>>,
) -> Result<ExportSyncReport, ScrobbleClientError> {
    let _inflight = claim_sync(scrobble_state, user_id, provider)?;
    let account = load_enabled_account(app_state, user_id, provider).await?;
    let ctx = sync_request(app_state, provider, &account);
    let binding_version = account.binding_version;

    let access = sync_access(ctx, &account).await?;
    if access.visible_library_ids.is_empty() {
        return Ok(ExportSyncReport::default());
    }

    let local_movies = emby_db::repo::scrobble::list_syncable_movies(
        &app_state.db,
        user_id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;
    let local_episodes = emby_db::repo::scrobble::list_syncable_episodes(
        &app_state.db,
        user_id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;

    // Fetch complete remote watched snapshots WITHOUT ETag so Diff is always
    // computed against full authoritative remote state.
    let remote_movies = unwrap_full_snapshot(
        scrobble_state
            .client
            .get_watched_movies(ctx, None, cancel_rx.as_deref_mut())
            .await,
        scrobble_state,
        user_id,
        provider,
        binding_version,
    )
    .await?;

    let remote_episodes = unwrap_full_snapshot(
        scrobble_state
            .client
            .get_watched_shows(ctx, None, cancel_rx.as_deref_mut())
            .await,
        scrobble_state,
        user_id,
        provider,
        binding_version,
    )
    .await?;

    let missing_movies = missing_movie_history(&local_movies, remote_movies);
    let missing_episodes = missing_episode_history(&local_episodes, remote_episodes);
    let mut report = ExportSyncReport::default();
    let chunks = build_history_payload_chunks(
        &missing_movies,
        &missing_episodes,
        true,
        PUSH_BATCH_CHUNK_SIZE,
    );
    for payload in chunks {
        if is_cancelled(cancel_rx.as_deref()) {
            return Err(ScrobbleClientError::Cancelled);
        }
        let counts = scrobble_state
            .client
            .sync_history(ctx, false, &payload, cancel_rx.as_deref_mut())
            .await?;
        report.movies_exported += counts.added_movies as usize;
        report.episodes_exported += counts.added_episodes as usize;
    }

    // Optional Trakt Collection sync (never executed for DuckLog).
    if provider.supports_collection() && account.sync_collection {
        let local_series = emby_db::repo::scrobble::list_syncable_series(
            &app_state.db,
            &access.visible_library_ids,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?;
        let remote_col_movies = scrobble_state
            .client
            .get_collection_movies(ctx, cancel_rx.as_deref_mut())
            .await?;
        let remote_col_shows = scrobble_state
            .client
            .get_collection_shows(ctx, cancel_rx.as_deref_mut())
            .await?;

        let col_movies = missing_collection_movies(&local_movies, remote_col_movies);
        let col_shows = missing_collection_items(
            local_series
                .iter()
                .map(|s| (&s.provider_ids, s.name.as_str(), s.production_year)),
            remote_col_shows,
        );

        for chunk in col_movies.chunks(PUSH_BATCH_CHUNK_SIZE) {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            let counts = scrobble_state
                .client
                .sync_collection_add(ctx, &json!({ "movies": chunk }), cancel_rx.as_deref_mut())
                .await?;
            report.collection_exported += counts.added_movies as usize;
        }

        for chunk in col_shows.chunks(PUSH_BATCH_CHUNK_SIZE) {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            let counts = scrobble_state
                .client
                .sync_collection_add(ctx, &json!({ "shows": chunk }), cancel_rx.as_deref_mut())
                .await?;
            let added = if counts.added_shows > 0 {
                counts.added_shows
            } else if counts.added_episodes > 0 {
                counts.added_episodes
            } else {
                chunk.len().saturating_sub(counts.not_found_shows as usize) as u64
            };
            report.collection_exported += added as usize;
        }
    }

    emby_db::repo::scrobble::update_sync_state(
        &app_state.db,
        user_id,
        provider.as_str(),
        binding_version,
        &account.last_activities,
        &account.last_etags,
        Utc::now(),
        None,
    )
    .await?;

    let summary = if provider.supports_collection() && account.sync_collection {
        format!(
            "导出已看电影 {} / 剧集 {}，片库 Collection {}",
            report.movies_exported, report.episodes_exported, report.collection_exported
        )
    } else {
        format!(
            "导出已看电影 {} / 剧集 {}",
            report.movies_exported, report.episodes_exported
        )
    };
    scrobble_state.push_log(user_id, provider, "sync.export", true, summary);
    Ok(report)
}

/// Targeted post-scrape / post-scan pull for newly identified local media
/// versions. Fetches ONLY categories needed by the newly identified items
/// without `If-None-Match` or `last_activities` short-circuiting (so older
/// remote watches still match newly ingested local files), never unmarks
/// existing local items, and leaves incremental sync cursors untouched.
///
/// Returns `Ok(true)` when any eligible account skipped processing because its
/// sync lock was busy or hit a transient database error, signaling the
/// dispatcher to re-queue `version_ids` for another debounce wakeup.
pub async fn import_newly_identified_items(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    version_ids: Vec<i64>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<bool, ScrobbleClientError> {
    if version_ids.is_empty() || is_cancelled(Some(shutdown_rx)) {
        return Ok(false);
    }
    let accounts = emby_db::repo::scrobble::list_enabled_active(&app_state.db).await?;
    let eligible: Vec<UserScrobbleAccountRow> = accounts
        .into_iter()
        .filter(|a| a.import_watched_enabled || a.import_playback_progress)
        .collect();
    if eligible.is_empty() {
        return Ok(false);
    }

    let mut any_account_busy_or_transient_db = false;
    for account in eligible {
        if is_cancelled(Some(shutdown_rx)) {
            return Err(ScrobbleClientError::Cancelled);
        }
        let Some(provider) = ScrobbleProvider::parse(&account.provider) else {
            continue;
        };
        let Some(_inflight) =
            try_claim_sync_with_retry(scrobble_state, account.user_id, provider, shutdown_rx)
                .await?
        else {
            debug!(
                user_id = %account.user_id,
                %provider,
                "Deferring post-scrape scrobble sync for re-queue because another sync is in flight"
            );
            any_account_busy_or_transient_db = true;
            continue;
        };
        match import_newly_identified_for_account(
            app_state,
            scrobble_state,
            account.user_id,
            provider,
            &version_ids,
            shutdown_rx,
        )
        .await
        {
            Ok(()) => {}
            Err(ScrobbleClientError::Cancelled) => return Err(ScrobbleClientError::Cancelled),
            Err(ScrobbleClientError::ReauthRequired(_)) => {
                scrobble_state
                    .evict_account(account.user_id, provider, account.binding_version)
                    .await;
            }
            Err(err) => {
                if matches!(err, ScrobbleClientError::Database(_)) {
                    any_account_busy_or_transient_db = true;
                }
                warn!(
                    user_id = %account.user_id,
                    %provider,
                    error = %err,
                    "Post-scrape scrobble sync failed for account"
                );
            }
        }
    }
    Ok(any_account_busy_or_transient_db)
}

async fn try_claim_sync_with_retry(
    scrobble_state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<Option<InflightGuard<(Uuid, ScrobbleProvider)>>, ScrobbleClientError> {
    for attempt in 0..=LIBRARY_SCAN_CLAIM_RETRIES {
        if let Some(guard) = scrobble_state.sync_inflight.try_claim((user_id, provider)) {
            return Ok(Some(guard));
        }
        if attempt < LIBRARY_SCAN_CLAIM_RETRIES {
            sleep_cancellable(LIBRARY_SCAN_CLAIM_RETRY_WAIT, Some(shutdown_rx)).await?;
        }
    }
    Ok(None)
}

async fn import_newly_identified_for_account(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
    version_ids: &[i64],
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), ScrobbleClientError> {
    let account = load_enabled_account(app_state, user_id, provider).await?;
    if !account.import_watched_enabled && !account.import_playback_progress {
        return Ok(());
    }
    let ctx = sync_request(app_state, provider, &account);
    let access = sync_access(ctx, &account).await?;
    if access.visible_library_ids.is_empty() {
        return Ok(());
    }

    let mut local_movies = emby_db::repo::scrobble::list_syncable_movies_by_versions(
        &app_state.db,
        user_id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        version_ids,
    )
    .await?;
    local_movies.retain(|m| !ExternalMediaIds::from_provider_ids_json(&m.provider_ids).is_empty());

    let mut local_episodes = emby_db::repo::scrobble::list_syncable_episodes_by_versions(
        &app_state.db,
        user_id,
        &access.visible_library_ids,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
        version_ids,
    )
    .await?;
    local_episodes.retain(|ep| ResolvedEpisode::local(ep).is_some());

    if local_movies.is_empty() && local_episodes.is_empty() {
        return Ok(());
    }

    let mut movies_marked = 0usize;
    let mut episodes_marked = 0usize;
    let mut progress_updated = 0usize;
    let mut watched_at_by_data_key: HashMap<String, DateTime<Utc>> = HashMap::new();

    if !local_movies.is_empty()
        && account.import_watched_enabled
        && let ConditionalFetch::Data { items, .. } = scrobble_state
            .client
            .get_watched_movies(ctx, None, Some(shutdown_rx))
            .await?
    {
        let changes = match_watched_movies(&local_movies, &items.records, false);
        movies_marked = emby_db::repo::scrobble::apply_remote_watched_batch(
            &app_state.db,
            user_id,
            provider.as_str(),
            account.binding_version,
            &changes.watched,
        )
        .await?;
        for update in changes.watched {
            if let Some(ts) = update.watched_at {
                watched_at_by_data_key.insert(update.expected_user_data_key, ts);
            }
        }
    }

    if !local_episodes.is_empty()
        && account.import_watched_enabled
        && let ConditionalFetch::Data { items, .. } = scrobble_state
            .client
            .get_watched_shows(ctx, None, Some(shutdown_rx))
            .await?
    {
        let changes = match_watched_episodes(&local_episodes, &items.records, false);
        episodes_marked = emby_db::repo::scrobble::apply_remote_watched_batch(
            &app_state.db,
            user_id,
            provider.as_str(),
            account.binding_version,
            &changes.watched,
        )
        .await?;
        for update in changes.watched {
            if let Some(ts) = update.watched_at {
                watched_at_by_data_key.insert(update.expected_user_data_key, ts);
            }
        }
    }

    if !local_movies.is_empty()
        && account.import_playback_progress
        && let ConditionalFetch::Data { items, .. } = scrobble_state
            .client
            .get_playback_items(ctx, "movies", None, Some(shutdown_rx))
            .await?
    {
        let updates = match_resume_movies(&local_movies, &items, &watched_at_by_data_key);
        progress_updated += emby_db::repo::scrobble::apply_remote_resume_batch(
            &app_state.db,
            user_id,
            provider.as_str(),
            account.binding_version,
            &updates,
        )
        .await?;
    }

    if !local_episodes.is_empty()
        && account.import_playback_progress
        && let ConditionalFetch::Data { items, .. } = scrobble_state
            .client
            .get_playback_items(ctx, "episodes", None, Some(shutdown_rx))
            .await?
    {
        let updates = match_resume_episodes(&local_episodes, &items, &watched_at_by_data_key);
        progress_updated += emby_db::repo::scrobble::apply_remote_resume_batch(
            &app_state.db,
            user_id,
            provider.as_str(),
            account.binding_version,
            &updates,
        )
        .await?;
    }

    if movies_marked + episodes_marked + progress_updated > 0 {
        app_state.invalidate_user_media_read_cache(user_id).await;
        scrobble_state.push_log(
            user_id,
            provider,
            "sync.library_scan",
            true,
            format!(
                "新入库自动同步：已看电影 {movies_marked} / 剧集 {episodes_marked}，续播进度 {progress_updated}"
            ),
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDirection {
    Import,
    Export,
}

pub async fn run_scheduled_provider_sync(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    provider: ScrobbleProvider,
    task_key: &str,
    sync_direction: SyncDirection,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let accounts =
        emby_db::repo::scrobble::list_enabled_active_by_provider(&app_state.db, provider.as_str())
            .await
            .map_err(|e| e.to_string())?;
    let total = accounts.len();
    if total == 0 {
        return Ok(());
    }
    let direction = if sync_direction == SyncDirection::Export {
        "export"
    } else {
        "import"
    };
    let mut failures = Vec::new();
    for (idx, account) in accounts.into_iter().enumerate() {
        if *cancel_rx.borrow() {
            return Err("Cancelled".into());
        }
        let outcome = if sync_direction == SyncDirection::Export {
            export_user(
                app_state,
                scrobble_state,
                account.user_id,
                provider,
                Some(cancel_rx),
            )
            .await
            .map(|report| {
                info!(
                    user_id = %account.user_id,
                    %provider,
                    movies = report.movies_exported,
                    episodes = report.episodes_exported,
                    collection = report.collection_exported,
                    "Scheduled scrobble export completed for account"
                );
            })
        } else {
            import_user(
                app_state,
                scrobble_state,
                account.user_id,
                provider,
                false,
                Some(cancel_rx),
            )
            .await
            .map(|report| {
                info!(
                    user_id = %account.user_id,
                    %provider,
                    movies = report.movies_marked,
                    episodes = report.episodes_marked,
                    progress = report.progress_updated,
                    skipped = report.skipped_unchanged,
                    "Scheduled scrobble import completed for account"
                );
            })
        };
        match outcome {
            Ok(()) => {}
            Err(ScrobbleClientError::Cancelled) => return Err("Cancelled".into()),
            Err(err) => {
                warn!(
                    user_id = %account.user_id,
                    %provider,
                    direction,
                    error = %err,
                    "Scheduled scrobble {direction} failed for account"
                );
                failures.push(format!("{}({}): {}", account.user_id, provider, err));
            }
        }
        let progress = (((idx + 1) as f32) / (total as f32)) * 100.0;
        let _ = emby_db::repo::tasks::set_progress_by_key(&app_state.db, task_key, progress).await;
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

async fn unwrap_full_snapshot<T>(
    fetched: Result<ConditionalFetch<WatchedSnapshot<T>>, ScrobbleClientError>,
    scrobble_state: &ScrobbleState,
    user_id: Uuid,
    provider: ScrobbleProvider,
    binding_version: i64,
) -> Result<Vec<T>, ScrobbleClientError> {
    match fetched {
        Ok(ConditionalFetch::Data { items, .. }) if items.complete => Ok(items.records),
        Ok(_) => Err(ScrobbleClientError::IncompleteSnapshot(
            "导出对比需要完整的远端已看记录".into(),
        )),
        Err(err) => {
            if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                scrobble_state
                    .evict_account(user_id, provider, binding_version)
                    .await;
            }
            Err(err)
        }
    }
}

// ── Matching & Incremental Cursor Helpers ────────────────────

fn should_fetch_category(
    force_full: bool,
    remote_ts: Option<&str>,
    saved_ts: Option<&str>,
) -> bool {
    if force_full {
        return true;
    }
    match (remote_ts, saved_ts) {
        (Some(remote), Some(saved)) => remote != saved,
        _ => true,
    }
}

fn saved_activity<'a>(
    activities: &'a Map<String, Value>,
    section: &str,
    field: &str,
) -> Option<&'a str> {
    activities
        .get(section)
        .and_then(|v| v.get(field))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn set_saved_activity(
    activities: &mut Map<String, Value>,
    section: &str,
    field: &str,
    value: Option<&str>,
) {
    let Some(ts) = value.filter(|s| !s.is_empty()) else {
        return;
    };
    let entry = activities
        .entry(section.to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    if let Some(obj) = entry.as_object_mut() {
        obj.insert(field.to_string(), json!(ts));
    }
}

fn replace_etags_for_prefix(
    etags_map: &mut Map<String, Value>,
    prefix: &str,
    new_entries: Vec<(String, String)>,
) {
    etags_map.retain(|k, _| !k.starts_with(prefix));
    for (path, etag) in new_entries {
        etags_map.insert(path, json!(etag));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_category_check_respects_force_full_and_activity_changes() {
        assert!(!should_fetch_category(
            false,
            Some("2026-01-01T00:00:00Z"),
            Some("2026-01-01T00:00:00Z")
        ));
        assert!(should_fetch_category(
            true,
            Some("2026-01-01T00:00:00Z"),
            Some("2026-01-01T00:00:00Z")
        ));
        assert!(should_fetch_category(
            false,
            Some("2026-01-02T00:00:00Z"),
            Some("2026-01-01T00:00:00Z")
        ));
        assert!(should_fetch_category(
            false,
            None,
            Some("2026-01-01T00:00:00Z")
        ));
    }
}
