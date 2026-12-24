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
use emby_core::state::AppState;
use emby_db::models::UserScrobbleAccountRow;
use emby_db::repo::scrobble::{
    RemoteResumeUpdate, RemoteUnwatchedUpdate, RemoteWatchedUpdate, SyncableEpisodeRow,
    SyncableMovieRow,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

use crate::access::UserAccessContext;
use crate::scrobble::client::{
    ConditionalFetch, LastActivitiesSnapshot, RemotePlaybackItem, RemoteWatchedEpisode,
    RemoteWatchedMovie, ScrobbleClientError, WatchedSnapshot, is_cancelled,
};
use crate::scrobble::dispatcher::{ScrobbleState, build_history_payload_chunks};
use crate::scrobble::provider::{ExternalMediaIds, ScrobbleProvider, resolve_episode_series_ids};

const SYNC_RATE_WAIT_BUDGET: Duration = Duration::from_secs(60);
const PUSH_BATCH_CHUNK_SIZE: usize = 100;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ImportSyncReport {
    pub movies_marked: usize,
    pub episodes_marked: usize,
    pub unmarked: usize,
    pub progress_updated: usize,
    pub skipped_unchanged: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExportSyncReport {
    pub movies_exported: usize,
    pub episodes_exported: usize,
    pub collection_exported: usize,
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
    let Some(_inflight) = scrobble_state.sync_inflight.try_claim((user_id, provider)) else {
        return Err(ScrobbleClientError::Upstream {
            status: Some(409),
            message: "该账号已有同步任务正在进行中，请稍候".into(),
        });
    };

    let account = emby_db::repo::scrobble::get(&app_state.db, user_id, provider.as_str())
        .await?
        .ok_or(ScrobbleClientError::AccountDisconnected)?;
    if !account.enabled {
        return Err(ScrobbleClientError::ReauthRequired(
            "账号同步已暂停或授权已失效".into(),
        ));
    }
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

    let access = UserAccessContext::load(app_state, user_id).await?;
    let excluded: HashSet<i64> = account.excluded_library_ids.iter().copied().collect();
    let effective_libraries: Vec<i64> = access
        .visible_library_ids
        .iter()
        .copied()
        .filter(|id| !excluded.contains(id))
        .collect();

    if effective_libraries.is_empty() {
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
        .get_last_activities(
            app_state,
            user_id,
            provider,
            Some(binding_version),
            SYNC_RATE_WAIT_BUDGET,
            cancel_rx.as_deref_mut(),
        )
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
            &effective_libraries,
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
            &effective_libraries,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?
    } else {
        Vec::new()
    };

    let mut run = ImportRun {
        app_state,
        scrobble_state,
        account: &account,
        provider,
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
    app_state: &'a AppState,
    scrobble_state: &'a ScrobbleState,
    account: &'a UserScrobbleAccountRow,
    provider: ScrobbleProvider,
    next_activities: Map<String, Value>,
    next_etags: Map<String, Value>,
    saved_etags: Option<Map<String, Value>>,
    watched_at_by_data_key: HashMap<String, DateTime<Utc>>,
    report: ImportSyncReport,
}

#[derive(Default)]
struct WatchedChanges {
    watched: Vec<RemoteWatchedUpdate>,
    unwatched: Vec<RemoteUnwatchedUpdate>,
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
        let app_state = self.app_state;
        let scrobble_state = self.scrobble_state;
        let user_id = self.account.user_id;
        let provider = self.provider;
        let binding_version = self.account.binding_version;
        let mut pending = PendingWatched::default();
        if movies_watched_changed {
            let fetched = scrobble_state
                .client
                .get_watched_movies(
                    app_state,
                    user_id,
                    provider,
                    self.saved_etags.as_ref(),
                    Some(binding_version),
                    SYNC_RATE_WAIT_BUDGET,
                    cancel_rx.as_deref_mut(),
                )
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
                .get_watched_shows(
                    app_state,
                    user_id,
                    provider,
                    self.saved_etags.as_ref(),
                    Some(binding_version),
                    SYNC_RATE_WAIT_BUDGET,
                    cancel_rx.as_deref_mut(),
                )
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
        if pending.incomplete && !self.account.skip_unwatched_import {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "已看记录不完整或存在重复条目，已跳过取消已看".into(),
            ));
        }
        self.report.unmarked = emby_db::repo::scrobble::apply_remote_unwatched_batch(
            &app_state.db,
            user_id,
            provider.as_str(),
            binding_version,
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
        let reverse = !self.account.skip_unwatched_import;
        let changes = match_items(&items.records, reverse && items.complete);
        let count = emby_db::repo::scrobble::apply_remote_watched_batch(
            &self.app_state.db,
            self.account.user_id,
            self.provider.as_str(),
            self.account.binding_version,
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
        let user_id = self.account.user_id;
        let fetched = self
            .scrobble_state
            .client
            .get_playback_items(
                self.app_state,
                user_id,
                self.provider,
                category,
                self.saved_etags.as_ref(),
                Some(self.account.binding_version),
                SYNC_RATE_WAIT_BUDGET,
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
                &self.app_state.db,
                user_id,
                self.provider.as_str(),
                self.account.binding_version,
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
    let Some(_inflight) = scrobble_state.sync_inflight.try_claim((user_id, provider)) else {
        return Err(ScrobbleClientError::Upstream {
            status: Some(409),
            message: "该账号已有同步任务正在进行中，请稍候".into(),
        });
    };

    let account = emby_db::repo::scrobble::get(&app_state.db, user_id, provider.as_str())
        .await?
        .ok_or(ScrobbleClientError::AccountDisconnected)?;
    if !account.enabled {
        return Err(ScrobbleClientError::ReauthRequired(
            "账号同步已暂停或授权已失效".into(),
        ));
    }
    let binding_version = account.binding_version;

    let access = UserAccessContext::load(app_state, user_id).await?;
    let excluded: HashSet<i64> = account.excluded_library_ids.iter().copied().collect();
    let effective_libraries: Vec<i64> = access
        .visible_library_ids
        .iter()
        .copied()
        .filter(|id| !excluded.contains(id))
        .collect();

    if effective_libraries.is_empty() {
        return Ok(ExportSyncReport::default());
    }

    let local_movies = emby_db::repo::scrobble::list_syncable_movies(
        &app_state.db,
        user_id,
        &effective_libraries,
        access.parental_rating_limit,
        access.policy_tags(),
        access.policy_inclusive(),
    )
    .await?;
    let local_episodes = emby_db::repo::scrobble::list_syncable_episodes(
        &app_state.db,
        user_id,
        &effective_libraries,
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
            .get_watched_movies(
                app_state,
                user_id,
                provider,
                None,
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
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
            .get_watched_shows(
                app_state,
                user_id,
                provider,
                None,
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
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
            .sync_history(
                app_state,
                user_id,
                provider,
                false,
                &payload,
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await?;
        report.movies_exported += counts.added_movies as usize;
        report.episodes_exported += counts.added_episodes as usize;
    }

    // Optional Trakt Collection sync (never executed for DuckLog).
    if provider.supports_collection() && account.sync_collection {
        let local_series = emby_db::repo::scrobble::list_syncable_series(
            &app_state.db,
            &effective_libraries,
            access.parental_rating_limit,
            access.policy_tags(),
            access.policy_inclusive(),
        )
        .await?;
        let remote_col_movies = scrobble_state
            .client
            .get_collection_movies(
                app_state,
                user_id,
                provider,
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await?;
        let remote_col_shows = scrobble_state
            .client
            .get_collection_shows(
                app_state,
                user_id,
                provider,
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await?;

        let col_movies = missing_collection_items(
            local_movies
                .iter()
                .map(|m| (&m.provider_ids, m.name.as_str(), m.production_year)),
            remote_col_movies,
        );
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
                .sync_collection_add(
                    app_state,
                    user_id,
                    provider,
                    &json!({ "movies": chunk }),
                    Some(binding_version),
                    SYNC_RATE_WAIT_BUDGET,
                    cancel_rx.as_deref_mut(),
                )
                .await?;
            report.collection_exported += counts.added_movies as usize;
        }

        for chunk in col_shows.chunks(PUSH_BATCH_CHUNK_SIZE) {
            if is_cancelled(cancel_rx.as_deref()) {
                return Err(ScrobbleClientError::Cancelled);
            }
            let counts = scrobble_state
                .client
                .sync_collection_add(
                    app_state,
                    user_id,
                    provider,
                    &json!({ "shows": chunk }),
                    Some(binding_version),
                    SYNC_RATE_WAIT_BUDGET,
                    cancel_rx.as_deref_mut(),
                )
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

/// Scheduled-task entrypoint: imports playstates for all enabled active accounts
/// on a single provider (`Trakt` or `DuckLog`).
pub async fn run_scheduled_import_provider(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    provider: ScrobbleProvider,
    task_key: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    run_scheduled_provider_sync(
        app_state,
        scrobble_state,
        provider,
        task_key,
        false,
        cancel_rx,
    )
    .await
}

/// Scheduled-task entrypoint: exports playstates for all enabled active accounts
/// on a single provider (`Trakt` or `DuckLog`).
pub async fn run_scheduled_export_provider(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    provider: ScrobbleProvider,
    task_key: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    run_scheduled_provider_sync(
        app_state,
        scrobble_state,
        provider,
        task_key,
        true,
        cancel_rx,
    )
    .await
}

async fn run_scheduled_provider_sync(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    provider: ScrobbleProvider,
    task_key: &str,
    is_export: bool,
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
    let direction = if is_export { "export" } else { "import" };
    let mut failures = Vec::new();
    for (idx, account) in accounts.into_iter().enumerate() {
        if *cancel_rx.borrow() {
            return Err("Cancelled".into());
        }
        let outcome = if is_export {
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

#[derive(PartialEq, Eq, Hash)]
enum ProviderKey {
    Tmdb(u64),
    Imdb(String),
    Tvdb(u64),
}

// ExternalMediaIds::matches compares only the first provider present on
// both sides. Each key carries the presence bits of higher-priority IDs.
// Two rows may match on this key exactly when those bits are disjoint.
fn provider_keys(ids: &ExternalMediaIds) -> impl Iterator<Item = (ProviderKey, usize)> {
    let tmdb = usize::from(ids.tmdb.is_some());
    let imdb = usize::from(ids.imdb.is_some()) << 1;
    [
        ids.tmdb.map(|id| (ProviderKey::Tmdb(id), 0)),
        ids.imdb
            .as_ref()
            .map(|id| (ProviderKey::Imdb(id.to_ascii_lowercase()), tmdb)),
        ids.tvdb.map(|id| (ProviderKey::Tvdb(id), tmdb | imdb)),
    ]
    .into_iter()
    .flatten()
}

type EpisodeKey = Option<(i32, i32)>;
type Candidates = [Option<usize>; 4];

// Keep one winner per presence mask. Even a provider ID shared by the
// entire snapshot costs at most four probes, including conflicting IDs.
struct RemoteIndex<'a, T, Rank> {
    rows: &'a [T],
    winners: HashMap<(EpisodeKey, ProviderKey), Candidates>,
    rank: fn(usize, &T) -> Rank,
}

impl<'a, T, Rank: Ord> RemoteIndex<'a, T, Rank> {
    fn build(
        rows: &'a [T],
        identity: impl Fn(&T) -> Option<(&ExternalMediaIds, EpisodeKey)>,
        rank: fn(usize, &T) -> Rank,
    ) -> Self {
        let mut winners = HashMap::<_, Candidates>::new();
        for (i, row) in rows.iter().enumerate() {
            let Some((ids, episode)) = identity(row) else {
                continue;
            };
            for (key, mask) in provider_keys(ids) {
                let slot = &mut winners.entry((episode, key)).or_default()[mask];
                if slot.is_none_or(|old| rank(i, row) > rank(old, &rows[old])) {
                    *slot = Some(i);
                }
            }
        }
        Self {
            rows,
            winners,
            rank,
        }
    }

    fn find(&self, ids: &ExternalMediaIds, episode: EpisodeKey) -> Option<&'a T> {
        let rank = |i: usize| (self.rank)(i, &self.rows[i]);
        let mut best = None;
        for (key, mask) in provider_keys(ids) {
            let Some(candidates) = self.winners.get(&(episode, key)) else {
                continue;
            };
            for (other, &candidate) in candidates.iter().enumerate() {
                if mask & other == 0
                    && let Some(i) = candidate
                    && best.is_none_or(|old| rank(i) > rank(old))
                {
                    best = Some(i);
                }
            }
        }
        best.map(|i| &self.rows[i])
    }
}

fn watched_movie_index(
    rows: &[RemoteWatchedMovie],
) -> RemoteIndex<'_, RemoteWatchedMovie, Reverse<usize>> {
    RemoteIndex::build(rows, |r| Some((&r.ids, None)), |i, _| Reverse(i))
}

fn watched_episode_index(
    rows: &[RemoteWatchedEpisode],
) -> RemoteIndex<'_, RemoteWatchedEpisode, Reverse<usize>> {
    RemoteIndex::build(
        rows,
        |r| Some((&r.show_ids, Some((r.season, r.number)))),
        |i, _| Reverse(i),
    )
}

fn collection_index(
    rows: &[ExternalMediaIds],
) -> RemoteIndex<'_, ExternalMediaIds, Reverse<usize>> {
    RemoteIndex::build(rows, |ids| Some((ids, None)), |i, _| Reverse(i))
}

// Iterator::max_by_key chose the last record on equal pause timestamps.
fn playback_index(
    rows: &[RemotePlaybackItem],
    movies: bool,
) -> RemoteIndex<'_, RemotePlaybackItem, (DateTime<Utc>, usize)> {
    RemoteIndex::build(
        rows,
        |r| {
            if r.is_movie != movies {
                return None;
            }
            let episode = if movies {
                None
            } else {
                Some((r.season?, r.number?))
            };
            Some((&r.ids, episode))
        },
        |i, r| (r.paused_at, i),
    )
}

// Consume each snapshot and release its index before the next pass or
// network request. Only the missing payloads need to survive the diff.
fn missing_movie_history(
    local_movies: &[SyncableMovieRow],
    remote_movies: Vec<RemoteWatchedMovie>,
) -> Vec<(ExternalMediaIds, String, Option<i32>, DateTime<Utc>)> {
    let movies = watched_movie_index(&remote_movies);
    let mut missing_movies = Vec::new();
    for movie in local_movies {
        if !movie.played {
            continue;
        }
        let ids = ExternalMediaIds::from_provider_ids_json(&movie.provider_ids);
        if ids.is_empty() {
            continue;
        }
        if movies.find(&ids, None).is_some() {
            continue;
        }
        missing_movies.push((
            ids,
            movie.name.clone(),
            movie.production_year,
            movie.last_played_date.unwrap_or_else(Utc::now),
        ));
    }
    missing_movies
}

fn missing_episode_history(
    local_episodes: &[SyncableEpisodeRow],
    remote_episodes: Vec<RemoteWatchedEpisode>,
) -> Vec<(ExternalMediaIds, i32, i32, DateTime<Utc>)> {
    let episodes = watched_episode_index(&remote_episodes);
    let mut missing_episodes = Vec::new();
    for ep in local_episodes {
        if !ep.played {
            continue;
        }
        let (Some(season), Some(number)) = (ep.season_number, ep.episode_number) else {
            continue;
        };
        let show_ids =
            resolve_episode_series_ids(ep.series_provider_ids.as_ref(), &ep.episode_provider_ids);
        if show_ids.is_empty() {
            continue;
        }
        if episodes.find(&show_ids, Some((season, number))).is_some() {
            continue;
        }
        missing_episodes.push((
            show_ids,
            season,
            number,
            ep.last_played_date.unwrap_or_else(Utc::now),
        ));
    }
    missing_episodes
}

fn missing_collection_items<'a>(
    local: impl Iterator<Item = (&'a Value, &'a str, Option<i32>)>,
    remote: Vec<ExternalMediaIds>,
) -> Vec<Value> {
    let index = collection_index(&remote);
    local
        .filter_map(|(provider_ids, name, year)| {
            let ids = ExternalMediaIds::from_provider_ids_json(provider_ids);
            if ids.is_empty() || index.find(&ids, None).is_some() {
                return None;
            }
            let mut entry = json!({ "ids": ids.to_trakt_ids_json()?, "title": name });
            if let Some(year) = year {
                entry["year"] = json!(year);
            }
            Some(entry)
        })
        .collect()
}

fn match_watched_movies(
    local_movies: &[SyncableMovieRow],
    remote_movies: &[RemoteWatchedMovie],
    reverse: bool,
) -> WatchedChanges {
    let index = watched_movie_index(remote_movies);
    let mut changes = WatchedChanges::default();
    for local in local_movies {
        let ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if ids.is_empty() {
            continue;
        }
        if let Some(remote) = index.find(&ids, None) {
            changes.watched.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                watched_at: remote.last_watched_at,
                plays: remote.plays,
            });
        } else if reverse && local.played {
            changes.unwatched.push(RemoteUnwatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                observed_updated_at: local.playback_position_updated_at,
                observed_last_played_at: local.last_played_date,
            });
        }
    }
    changes
}

fn match_watched_episodes(
    local_episodes: &[SyncableEpisodeRow],
    remote_episodes: &[RemoteWatchedEpisode],
    reverse: bool,
) -> WatchedChanges {
    let index = watched_episode_index(remote_episodes);
    let mut changes = WatchedChanges::default();
    for local in local_episodes {
        // Strictly distinguish `Some(0)` (Specials) from `None` (unknown season).
        let (Some(season), Some(number)) = (local.season_number, local.episode_number) else {
            continue;
        };
        let local_show_ids = resolve_episode_series_ids(
            local.series_provider_ids.as_ref(),
            &local.episode_provider_ids,
        );
        if local_show_ids.is_empty() {
            continue;
        }
        if let Some(remote) = index.find(&local_show_ids, Some((season, number))) {
            changes.watched.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                watched_at: remote.last_watched_at,
                plays: remote.plays,
            });
        } else if reverse && local.played {
            changes.unwatched.push(RemoteUnwatchedUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                observed_updated_at: local.playback_position_updated_at,
                observed_last_played_at: local.last_played_date,
            });
        }
    }
    changes
}

/// Converts a Trakt/DuckLog playback percentage `(0.0, 100.0)` into valid
/// in-bounds ticks strictly below `runtime_ticks`, rejecting NaN/infinite,
/// zero/negative, or at/past-EOF (`>= 100%`) percentages.
fn resume_ticks_from_progress(progress: f64, runtime_ticks: i64) -> Option<i64> {
    if !progress.is_finite() || progress <= 0.0 || progress >= 100.0 || runtime_ticks <= 0 {
        return None;
    }
    let ticks = ((progress / 100.0) * runtime_ticks as f64).round() as i64;
    (ticks > 0 && ticks < runtime_ticks).then_some(ticks)
}

fn match_resume_movies(
    local_movies: &[SyncableMovieRow],
    remote_playback: &[RemotePlaybackItem],
    watched_at_by_data_key: &HashMap<String, DateTime<Utc>>,
) -> Vec<RemoteResumeUpdate> {
    let index = playback_index(remote_playback, true);
    let mut updates = Vec::new();
    for local in local_movies {
        let Some(runtime) = local.run_time_ticks.filter(|&rt| rt > 0) else {
            continue;
        };
        let local_ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if local_ids.is_empty() {
            continue;
        }
        let Some(remote) = index.find(&local_ids, None) else {
            continue;
        };
        if watched_at_by_data_key
            .get(&local.data_key)
            .is_some_and(|watched_at| *watched_at >= remote.paused_at)
        {
            continue;
        }
        if let Some(position_ticks) = resume_ticks_from_progress(remote.progress, runtime) {
            updates.push(RemoteResumeUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                position_ticks,
                paused_at: remote.paused_at,
            });
        }
    }
    updates
}

fn match_resume_episodes(
    local_episodes: &[SyncableEpisodeRow],
    remote_playback: &[RemotePlaybackItem],
    watched_at_by_data_key: &HashMap<String, DateTime<Utc>>,
) -> Vec<RemoteResumeUpdate> {
    let index = playback_index(remote_playback, false);
    let mut updates = Vec::new();
    for local in local_episodes {
        let Some(runtime) = local.run_time_ticks.filter(|&rt| rt > 0) else {
            continue;
        };
        let (Some(season), Some(number)) = (local.season_number, local.episode_number) else {
            continue;
        };
        let local_show_ids = resolve_episode_series_ids(
            local.series_provider_ids.as_ref(),
            &local.episode_provider_ids,
        );
        if local_show_ids.is_empty() {
            continue;
        }
        let Some(remote) = index.find(&local_show_ids, Some((season, number))) else {
            continue;
        };
        if watched_at_by_data_key
            .get(&local.data_key)
            .is_some_and(|watched_at| *watched_at >= remote.paused_at)
        {
            continue;
        }
        if let Some(position_ticks) = resume_ticks_from_progress(remote.progress, runtime) {
            updates.push(RemoteResumeUpdate {
                version_id: local.version_id,
                expected_user_data_key: local.data_key.clone(),
                position_ticks,
                paused_at: remote.paused_at,
            });
        }
    }
    updates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_matches_agree_with_provider_priority_and_snapshot_order() {
        let mut combinations = Vec::new();
        for tmdb in [None, Some(1), Some(2)] {
            for imdb in [None, Some("tt1"), Some("TT1"), Some("tt2")] {
                for tvdb in [None, Some(1), Some(2)] {
                    combinations.push(ExternalMediaIds {
                        tmdb,
                        imdb: imdb.map(str::to_owned),
                        tvdb,
                    });
                }
            }
        }
        // Include single-row snapshots for explicit conflicts and larger
        // snapshots where an earlier fallback beats a later TMDB match.
        for size in [1, 5, combinations.len()] {
            for rows in combinations.windows(size) {
                let index = collection_index(rows);
                for local in &combinations {
                    let expected = rows.iter().find(|remote| local.matches(remote));
                    assert_eq!(index.find(local, None), expected, "{local:?} vs {rows:?}");
                }
            }
        }
    }

    #[test]
    fn playback_lookup_uses_latest_pause_then_last_tie_within_episode() {
        let now = Utc::now();
        let ids = ExternalMediaIds::from_provider_ids_json(&json!({"tmdb":1, "imdb":"tt1"}));
        let row = |provider_ids, number, progress, paused_at| RemotePlaybackItem {
            is_movie: false,
            ids: ExternalMediaIds::from_provider_ids_json(&provider_ids),
            season: Some(0),
            number: Some(number),
            progress,
            paused_at,
        };
        let rows = [
            row(json!({"tmdb":1}), 1, 10.0, now),
            row(json!({"imdb":"TT1"}), 1, 20.0, now),
            row(json!({"tmdb":1}), 1, 30.0, now - chrono::Duration::days(1)),
            row(json!({"tmdb":2, "imdb":"tt1"}), 1, 40.0, now),
            row(json!({"tmdb":1}), 2, 50.0, now),
        ];
        let index = playback_index(&rows, false);
        assert_eq!(index.find(&ids, Some((0, 1))).unwrap().progress, 20.0);
        assert_eq!(index.find(&ids, Some((0, 2))).unwrap().progress, 50.0);
        assert!(index.find(&ids, Some((1, 1))).is_none());
        assert!(playback_index(&rows, true).find(&ids, None).is_none());
    }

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

    #[test]
    fn movie_matches_preserve_snapshot_identity_and_reverse_observations() {
        let now = Utc::now();
        let local = SyncableMovieRow {
            version_id: 101,
            library_id: 10,
            data_key: "movie:tmdb:101".into(),
            name: "Movie".into(),
            production_year: None,
            provider_ids: json!({"Tmdb":"101"}),
            run_time_ticks: None,
            played: true,
            play_count: 1,
            last_played_date: Some(now - chrono::Duration::days(1)),
            playback_position_ticks: 0,
            playback_position_updated_at: Some(now),
        };
        let movies = std::slice::from_ref(&local);
        assert!(
            match_watched_movies(movies, &[], false)
                .unwatched
                .is_empty()
        );
        let changes = match_watched_movies(movies, &[], true);
        let candidate = &changes.unwatched[0];
        assert_eq!(candidate.expected_user_data_key, local.data_key);
        assert_eq!(
            candidate.observed_updated_at,
            local.playback_position_updated_at
        );
        assert_eq!(candidate.observed_last_played_at, local.last_played_date);

        let remote = RemoteWatchedMovie {
            ids: ExternalMediaIds::from_provider_ids_json(&local.provider_ids),
            plays: 2,
            last_watched_at: None,
        };
        let changes = match_watched_movies(movies, &[remote], true);
        assert!(changes.unwatched.is_empty());
        assert_eq!(changes.watched[0].expected_user_data_key, local.data_key);
        assert_eq!(changes.watched[0].watched_at, None);
    }

    #[test]
    fn episode_matching_preserves_season_zero_specials_and_ignores_missing_season() {
        let ep_special = SyncableEpisodeRow {
            version_id: 100,
            library_id: 10,
            data_key: "ep:special".into(),
            name: "Special".into(),
            season_number: Some(0),
            episode_number: Some(1),
            series_name: Some("Show".into()),
            series_year: Some(2020),
            series_provider_ids: Some(json!({"Tmdb": "1396"})),
            episode_provider_ids: json!({}),
            run_time_ticks: Some(1000),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let ep_missing_season = SyncableEpisodeRow {
            version_id: 101,
            data_key: "ep:missing".into(),
            season_number: None,
            ..ep_special.clone()
        };
        let remote = vec![RemoteWatchedEpisode {
            show_ids: ExternalMediaIds {
                tmdb: Some(1396),
                imdb: None,
                tvdb: None,
            },
            season: 0,
            number: 1,
            plays: 1,
            last_watched_at: None,
        }];
        let changes =
            match_watched_episodes(&[ep_special.clone(), ep_missing_season], &remote, true);
        assert_eq!(changes.watched.len(), 1);
        assert_eq!(changes.watched[0].version_id, ep_special.version_id);
        assert_eq!(changes.watched[0].expected_user_data_key, "ep:special");
        assert_eq!(changes.watched[0].watched_at, None);
        assert!(changes.unwatched.is_empty());
    }

    #[test]
    fn resume_matching_rejects_nan_negative_and_at_or_above_100_percent_progress() {
        let runtime = 100_000_000_000_i64;
        let mk_movie = |tmdb: i64| SyncableMovieRow {
            version_id: tmdb,
            library_id: 10,
            data_key: format!("movie:tmdb:{tmdb}"),
            name: format!("Movie {tmdb}"),
            production_year: Some(2024),
            provider_ids: json!({ "Tmdb": tmdb.to_string() }),
            run_time_ticks: Some(runtime),
            played: false,
            play_count: 0,
            last_played_date: None,
            playback_position_ticks: 0,
            playback_position_updated_at: None,
        };
        let movies = vec![
            mk_movie(101),
            mk_movie(102),
            mk_movie(103),
            mk_movie(104),
            mk_movie(105),
            mk_movie(106),
        ];
        let now = Utc::now();
        let remote = vec![
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(101),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: 100.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(102),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: 125.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(103),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: f64::NAN,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(104),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: -10.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(105),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: 0.0,
                paused_at: now,
            },
            RemotePlaybackItem {
                is_movie: true,
                ids: ExternalMediaIds {
                    tmdb: Some(106),
                    imdb: None,
                    tvdb: None,
                },
                season: None,
                number: None,
                progress: 42.5,
                paused_at: now,
            },
        ];

        let updates = match_resume_movies(&movies, &remote, &HashMap::new());
        assert_eq!(
            updates.len(),
            1,
            "only valid (0, 100) progress should produce a resume update; got {updates:?}"
        );
        assert_eq!(updates[0].version_id, movies[5].version_id);
        assert_eq!(updates[0].expected_user_data_key, movies[5].data_key);
        assert_eq!(updates[0].position_ticks, 42_500_000_000);
    }
}
