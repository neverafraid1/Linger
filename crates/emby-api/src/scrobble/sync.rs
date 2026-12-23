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
use emby_db::repo::scrobble::{
    RemoteResumeUpdate, RemoteWatchedUpdate, SyncableEpisodeRow, SyncableMovieRow,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

use crate::routes::access::UserAccessContext;
use crate::scrobble::client::{
    ConditionalFetch, LastActivitiesSnapshot, RemotePlaybackItem, RemoteWatchedEpisode,
    RemoteWatchedMovie, ScrobbleClientError, is_cancelled,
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

    let access = UserAccessContext::load_for_app_state(app_state, user_id).await?;
    let excluded: HashSet<Uuid> = account.excluded_library_ids.iter().copied().collect();
    let effective_libraries: Vec<Uuid> = access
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

    let mut next_activities: Map<String, Value> = account
        .last_activities
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut next_etags: Map<String, Value> =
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
        let _ = emby_db::repo::scrobble::update_sync_state(
            &app_state.db,
            user_id,
            provider.as_str(),
            binding_version,
            &Value::Object(next_activities),
            &Value::Object(next_etags),
            Utc::now(),
            None,
        )
        .await;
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

    let mut report = ImportSyncReport::default();
    let mut any_db_write = false;
    let mut any_category_fetched_data = false;
    let mut watched_at_by_data_key: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut pending_unmark_movies: Vec<Uuid> = Vec::new();
    let mut pending_unmark_episodes: Vec<Uuid> = Vec::new();
    let mut first_error: Option<ScrobbleClientError> = None;

    // 1. Movies watched
    if movies_watched_changed {
        match scrobble_state
            .client
            .get_watched_movies(
                app_state,
                user_id,
                provider,
                saved_etags_for_cond.as_ref(),
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await
        {
            Ok(ConditionalFetch::NotModified) => {
                set_saved_activity(
                    &mut next_activities,
                    "movies",
                    "watched_at",
                    remote_activities
                        .as_ref()
                        .and_then(|a| a.movies_watched_at.as_deref()),
                );
            }
            Ok(ConditionalFetch::Data { items, etags }) => {
                if is_cancelled(cancel_rx.as_deref()) {
                    first_error = Some(ScrobbleClientError::Cancelled);
                } else {
                    any_category_fetched_data = true;
                    let (watched_updates, matched_data_keys) =
                        match_watched_movies(&local_movies, &items, &mut watched_at_by_data_key);
                    if !watched_updates.is_empty() {
                        let affected = emby_db::repo::scrobble::apply_remote_watched_batch(
                            &app_state.db,
                            user_id,
                            &watched_updates,
                        )
                        .await?;
                        report.movies_marked += affected;
                        if affected > 0 {
                            any_db_write = true;
                        }
                    }
                    if !account.skip_unwatched_import {
                        pending_unmark_movies = local_movies
                            .iter()
                            .filter(|m| {
                                m.played
                                    && !ExternalMediaIds::from_provider_ids_json(&m.provider_ids)
                                        .is_empty()
                                    && !matched_data_keys.contains(&m.data_key)
                            })
                            .map(|m| m.version_id)
                            .collect();
                    }
                    replace_etags_for_prefix(&mut next_etags, "/sync/watched/movies?", etags);
                    set_saved_activity(
                        &mut next_activities,
                        "movies",
                        "watched_at",
                        remote_activities
                            .as_ref()
                            .and_then(|a| a.movies_watched_at.as_deref()),
                    );
                }
            }
            Err(err) => {
                if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                    scrobble_state.evict_account(user_id, provider).await;
                }
                first_error = Some(err);
            }
        }
    }

    // 2. Episodes watched
    if first_error.is_none() && episodes_watched_changed {
        match scrobble_state
            .client
            .get_watched_shows(
                app_state,
                user_id,
                provider,
                saved_etags_for_cond.as_ref(),
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await
        {
            Ok(ConditionalFetch::NotModified) => {
                set_saved_activity(
                    &mut next_activities,
                    "episodes",
                    "watched_at",
                    remote_activities
                        .as_ref()
                        .and_then(|a| a.episodes_watched_at.as_deref()),
                );
            }
            Ok(ConditionalFetch::Data { items, etags }) => {
                if is_cancelled(cancel_rx.as_deref()) {
                    first_error = Some(ScrobbleClientError::Cancelled);
                } else {
                    any_category_fetched_data = true;
                    let (watched_updates, matched_data_keys) = match_watched_episodes(
                        &local_episodes,
                        &items,
                        &mut watched_at_by_data_key,
                    );
                    if !watched_updates.is_empty() {
                        let affected = emby_db::repo::scrobble::apply_remote_watched_batch(
                            &app_state.db,
                            user_id,
                            &watched_updates,
                        )
                        .await?;
                        report.episodes_marked += affected;
                        if affected > 0 {
                            any_db_write = true;
                        }
                    }
                    if !account.skip_unwatched_import {
                        pending_unmark_episodes = local_episodes
                            .iter()
                            .filter(|ep| {
                                ep.played
                                    && ep.season_number.is_some()
                                    && ep.episode_number.is_some()
                                    && !resolve_episode_series_ids(
                                        ep.series_provider_ids.as_ref(),
                                        &ep.episode_provider_ids,
                                    )
                                    .is_empty()
                                    && !matched_data_keys.contains(&ep.data_key)
                            })
                            .map(|ep| ep.version_id)
                            .collect();
                    }
                    replace_etags_for_prefix(&mut next_etags, "/sync/watched/shows?", etags);
                    set_saved_activity(
                        &mut next_activities,
                        "episodes",
                        "watched_at",
                        remote_activities
                            .as_ref()
                            .and_then(|a| a.episodes_watched_at.as_deref()),
                    );
                }
            }
            Err(err) => {
                if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                    scrobble_state.evict_account(user_id, provider).await;
                }
                first_error = Some(err);
            }
        }
    }

    // Apply reverse-unmark ONLY after ALL requested watched snapshots succeeded
    // cleanly without error or cancellation.
    if first_error.is_none() && !account.skip_unwatched_import {
        if is_cancelled(cancel_rx.as_deref()) {
            first_error = Some(ScrobbleClientError::Cancelled);
        } else {
            let mut all_unmark = pending_unmark_movies;
            all_unmark.extend(pending_unmark_episodes);
            if !all_unmark.is_empty() {
                let unmarked = emby_db::repo::scrobble::apply_remote_unwatched_batch(
                    &app_state.db,
                    user_id,
                    &all_unmark,
                )
                .await?;
                report.unmarked += unmarked;
                if unmarked > 0 {
                    any_db_write = true;
                }
            }
        }
    }

    // 3. Movie playback resume progress
    if first_error.is_none() && movies_paused_changed {
        match scrobble_state
            .client
            .get_playback_items(
                app_state,
                user_id,
                provider,
                "movies",
                saved_etags_for_cond.as_ref(),
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await
        {
            Ok(ConditionalFetch::NotModified) => {
                set_saved_activity(
                    &mut next_activities,
                    "movies",
                    "paused_at",
                    remote_activities
                        .as_ref()
                        .and_then(|a| a.movies_paused_at.as_deref()),
                );
            }
            Ok(ConditionalFetch::Data { items, etags }) => {
                if is_cancelled(cancel_rx.as_deref()) {
                    first_error = Some(ScrobbleClientError::Cancelled);
                } else {
                    any_category_fetched_data = true;
                    let resume_updates =
                        match_resume_movies(&local_movies, &items, &watched_at_by_data_key);
                    if !resume_updates.is_empty() {
                        let updated = emby_db::repo::scrobble::apply_remote_resume_batch(
                            &app_state.db,
                            user_id,
                            &resume_updates,
                        )
                        .await?;
                        report.progress_updated += updated;
                        if updated > 0 {
                            any_db_write = true;
                        }
                    }
                    replace_etags_for_prefix(&mut next_etags, "/sync/playback/movies?", etags);
                    set_saved_activity(
                        &mut next_activities,
                        "movies",
                        "paused_at",
                        remote_activities
                            .as_ref()
                            .and_then(|a| a.movies_paused_at.as_deref()),
                    );
                }
            }
            Err(err) => {
                if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                    scrobble_state.evict_account(user_id, provider).await;
                }
                first_error = Some(err);
            }
        }
    }

    // 4. Episode playback resume progress
    if first_error.is_none() && episodes_paused_changed {
        match scrobble_state
            .client
            .get_playback_items(
                app_state,
                user_id,
                provider,
                "episodes",
                saved_etags_for_cond.as_ref(),
                Some(binding_version),
                SYNC_RATE_WAIT_BUDGET,
                cancel_rx.as_deref_mut(),
            )
            .await
        {
            Ok(ConditionalFetch::NotModified) => {
                set_saved_activity(
                    &mut next_activities,
                    "episodes",
                    "paused_at",
                    remote_activities
                        .as_ref()
                        .and_then(|a| a.episodes_paused_at.as_deref()),
                );
            }
            Ok(ConditionalFetch::Data { items, etags }) => {
                if is_cancelled(cancel_rx.as_deref()) {
                    first_error = Some(ScrobbleClientError::Cancelled);
                } else {
                    any_category_fetched_data = true;
                    let resume_updates =
                        match_resume_episodes(&local_episodes, &items, &watched_at_by_data_key);
                    if !resume_updates.is_empty() {
                        let updated = emby_db::repo::scrobble::apply_remote_resume_batch(
                            &app_state.db,
                            user_id,
                            &resume_updates,
                        )
                        .await?;
                        report.progress_updated += updated;
                        if updated > 0 {
                            any_db_write = true;
                        }
                    }
                    replace_etags_for_prefix(&mut next_etags, "/sync/playback/episodes?", etags);
                    set_saved_activity(
                        &mut next_activities,
                        "episodes",
                        "paused_at",
                        remote_activities
                            .as_ref()
                            .and_then(|a| a.episodes_paused_at.as_deref()),
                    );
                }
            }
            Err(err) => {
                if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                    scrobble_state.evict_account(user_id, provider).await;
                }
                first_error = Some(err);
            }
        }
    }

    if any_db_write {
        app_state.invalidate_user_media_read_cache(user_id).await;
    }

    if let Some(err) = first_error {
        let msg = err.to_string();
        let _ = emby_db::repo::scrobble::update_sync_state(
            &app_state.db,
            user_id,
            provider.as_str(),
            binding_version,
            &Value::Object(next_activities),
            &Value::Object(next_etags),
            account.last_sync_at.unwrap_or_else(Utc::now),
            Some(&msg),
        )
        .await;
        scrobble_state.push_log(user_id, provider, "sync.import", false, &msg);
        return Err(err);
    }

    report.skipped_unchanged = !any_category_fetched_data;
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

    let access = UserAccessContext::load_for_app_state(app_state, user_id).await?;
    let excluded: HashSet<Uuid> = account.excluded_library_ids.iter().copied().collect();
    let effective_libraries: Vec<Uuid> = access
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
    let remote_movies = match scrobble_state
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
        .await
    {
        Ok(ConditionalFetch::Data { items, .. }) => items,
        Ok(ConditionalFetch::NotModified) => {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "Push Diff 收到意外的 304 响应".into(),
            ));
        }
        Err(err) => {
            if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                scrobble_state.evict_account(user_id, provider).await;
            }
            return Err(err);
        }
    };

    let remote_episodes = match scrobble_state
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
        .await
    {
        Ok(ConditionalFetch::Data { items, .. }) => items,
        Ok(ConditionalFetch::NotModified) => {
            return Err(ScrobbleClientError::IncompleteSnapshot(
                "Push Diff 收到意外的 304 响应".into(),
            ));
        }
        Err(err) => {
            if matches!(err, ScrobbleClientError::ReauthRequired(_)) {
                scrobble_state.evict_account(user_id, provider).await;
            }
            return Err(err);
        }
    };

    let mut missing_movies = Vec::new();
    for movie in &local_movies {
        if !movie.played {
            continue;
        }
        let ids = ExternalMediaIds::from_provider_ids_json(&movie.provider_ids);
        if ids.is_empty() {
            continue;
        }
        if remote_movies.iter().any(|r| r.ids.matches(&ids)) {
            continue;
        }
        missing_movies.push((
            ids,
            movie.name.clone(),
            movie.production_year,
            movie.last_played_date.unwrap_or_else(Utc::now),
        ));
    }

    let mut missing_episodes = Vec::new();
    for ep in &local_episodes {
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
        let already_remote = remote_episodes
            .iter()
            .any(|r| r.season == season && r.number == number && r.show_ids.matches(&show_ids));
        if already_remote {
            continue;
        }
        missing_episodes.push((
            show_ids,
            season,
            number,
            ep.last_played_date.unwrap_or_else(Utc::now),
        ));
    }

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

        let col_movies: Vec<Value> = local_movies
            .iter()
            .filter_map(|m| {
                let ids = ExternalMediaIds::from_provider_ids_json(&m.provider_ids);
                if ids.is_empty() || remote_col_movies.iter().any(|r| r.matches(&ids)) {
                    return None;
                }
                let mut entry = json!({ "ids": ids.to_trakt_ids_json()?, "title": m.name });
                if let Some(year) = m.production_year {
                    entry["year"] = json!(year);
                }
                Some(entry)
            })
            .collect();

        let col_shows: Vec<Value> = local_series
            .iter()
            .filter_map(|s| {
                let ids = ExternalMediaIds::from_provider_ids_json(&s.provider_ids);
                if ids.is_empty() || remote_col_shows.iter().any(|r| r.matches(&ids)) {
                    return None;
                }
                let mut entry = json!({ "ids": ids.to_trakt_ids_json()?, "title": s.name });
                if let Some(year) = s.production_year {
                    entry["year"] = json!(year);
                }
                Some(entry)
            })
            .collect();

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

    let _ = emby_db::repo::scrobble::update_sync_state(
        &app_state.db,
        user_id,
        provider.as_str(),
        binding_version,
        &account.last_activities,
        &account.last_etags,
        Utc::now(),
        None,
    )
    .await;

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
    let accounts =
        emby_db::repo::scrobble::list_enabled_active_by_provider(&app_state.db, provider.as_str())
            .await
            .map_err(|e| e.to_string())?;
    let total = accounts.len();
    if total == 0 {
        return Ok(());
    }
    let mut failures = Vec::new();
    for (idx, account) in accounts.into_iter().enumerate() {
        if *cancel_rx.borrow() {
            return Err("Cancelled".into());
        }
        let res = import_user(
            app_state,
            scrobble_state,
            account.user_id,
            provider,
            false,
            Some(cancel_rx),
        )
        .await;
        match res {
            Ok(report) => {
                info!(
                    user_id = %account.user_id,
                    %provider,
                    movies = report.movies_marked,
                    episodes = report.episodes_marked,
                    progress = report.progress_updated,
                    skipped = report.skipped_unchanged,
                    "Scheduled scrobble import completed for account"
                );
            }
            Err(ScrobbleClientError::Cancelled) => return Err("Cancelled".into()),
            Err(err) => {
                warn!(
                    user_id = %account.user_id,
                    %provider,
                    error = %err,
                    "Scheduled scrobble import failed for account"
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

/// Scheduled-task entrypoint: exports playstates for all enabled active accounts
/// on a single provider (`Trakt` or `DuckLog`).
pub async fn run_scheduled_export_provider(
    app_state: &AppState,
    scrobble_state: &ScrobbleState,
    provider: ScrobbleProvider,
    task_key: &str,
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
    let mut failures = Vec::new();
    for (idx, account) in accounts.into_iter().enumerate() {
        if *cancel_rx.borrow() {
            return Err("Cancelled".into());
        }
        let res = export_user(
            app_state,
            scrobble_state,
            account.user_id,
            provider,
            Some(cancel_rx),
        )
        .await;
        match res {
            Ok(report) => {
                info!(
                    user_id = %account.user_id,
                    %provider,
                    movies = report.movies_exported,
                    episodes = report.episodes_exported,
                    collection = report.collection_exported,
                    "Scheduled scrobble export completed for account"
                );
            }
            Err(ScrobbleClientError::Cancelled) => return Err("Cancelled".into()),
            Err(err) => {
                warn!(
                    user_id = %account.user_id,
                    %provider,
                    error = %err,
                    "Scheduled scrobble export failed for account"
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

fn match_watched_movies(
    local_movies: &[SyncableMovieRow],
    remote_movies: &[RemoteWatchedMovie],
    watched_at_by_data_key: &mut HashMap<String, DateTime<Utc>>,
) -> (Vec<RemoteWatchedUpdate>, HashSet<String>) {
    let mut updates = Vec::new();
    let mut matched_keys = HashSet::new();
    for local in local_movies {
        let local_ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if local_ids.is_empty() {
            continue;
        }
        if let Some(remote) = remote_movies.iter().find(|r| local_ids.matches(&r.ids)) {
            matched_keys.insert(local.data_key.clone());
            watched_at_by_data_key.insert(local.data_key.clone(), remote.last_watched_at);
            updates.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                watched_at: remote.last_watched_at,
                plays: remote.plays,
            });
        }
    }
    (updates, matched_keys)
}

fn match_watched_episodes(
    local_episodes: &[SyncableEpisodeRow],
    remote_episodes: &[RemoteWatchedEpisode],
    watched_at_by_data_key: &mut HashMap<String, DateTime<Utc>>,
) -> (Vec<RemoteWatchedUpdate>, HashSet<String>) {
    let mut updates = Vec::new();
    let mut matched_keys = HashSet::new();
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
        if let Some(remote) = remote_episodes.iter().find(|r| {
            r.season == season && r.number == number && local_show_ids.matches(&r.show_ids)
        }) {
            matched_keys.insert(local.data_key.clone());
            watched_at_by_data_key.insert(local.data_key.clone(), remote.last_watched_at);
            updates.push(RemoteWatchedUpdate {
                version_id: local.version_id,
                watched_at: remote.last_watched_at,
                plays: remote.plays,
            });
        }
    }
    (updates, matched_keys)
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
    let mut updates = Vec::new();
    for local in local_movies {
        let Some(runtime) = local.run_time_ticks.filter(|&rt| rt > 0) else {
            continue;
        };
        let local_ids = ExternalMediaIds::from_provider_ids_json(&local.provider_ids);
        if local_ids.is_empty() {
            continue;
        }
        let Some(remote) = remote_playback
            .iter()
            .filter(|r| r.is_movie && local_ids.matches(&r.ids))
            .max_by_key(|r| r.paused_at)
        else {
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
        let Some(remote) = remote_playback
            .iter()
            .filter(|r| {
                !r.is_movie
                    && r.season == Some(season)
                    && r.number == Some(number)
                    && local_show_ids.matches(&r.ids)
            })
            .max_by_key(|r| r.paused_at)
        else {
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
    fn episode_matching_preserves_season_zero_specials_and_ignores_missing_season() {
        let ep_special = SyncableEpisodeRow {
            version_id: Uuid::new_v4(),
            library_id: Uuid::new_v4(),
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
            version_id: Uuid::new_v4(),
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
            last_watched_at: Utc::now(),
        }];
        let mut watched_map = HashMap::new();
        let (updates, matched) = match_watched_episodes(
            &[ep_special.clone(), ep_missing_season],
            &remote,
            &mut watched_map,
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].version_id, ep_special.version_id);
        assert!(matched.contains("ep:special"));
        assert!(!matched.contains("ep:missing"));
    }

    #[test]
    fn resume_matching_rejects_nan_negative_and_at_or_above_100_percent_progress() {
        let runtime = 100_000_000_000_i64;
        let mk_movie = |tmdb: i64| SyncableMovieRow {
            version_id: Uuid::new_v4(),
            library_id: Uuid::new_v4(),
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
        assert_eq!(updates[0].position_ticks, 42_500_000_000);
    }
}
