//! Per-user migration stages:
//! 1. Watch state, resume progress, and favorites (`user_item_data` + `user_collection_data`)
//! 2. Personal video playlists (`playlists` + `playlist_items`)
//! 3. Optional Playback Reporting history (`playback_activity`)

use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, NaiveTime, Utc};
use emby_core::error::AppResult;
use emby_db::repo::{
    collections, items,
    playback_reporting::{ImportPlaybackHistoryResult, ImportedPlaybackActivity, uuid_to_raw},
    playlists,
    playstate::{self, ImportedUserItemData},
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use uuid::Uuid;

use super::*;

const USER_DATA_BATCH_SIZE: usize = 200;
const PLAYBACK_HISTORY_WINDOW_DAYS: i64 = 90;
const PLAYBACK_HISTORY_BATCH_SIZE: usize = 200;

#[derive(Debug, Clone)]
pub(super) struct ResolvedMigrationUser {
    pub(super) source_user_id: String,
    pub(super) target_user_id: Uuid,
    pub(super) target_name: String,
}

#[derive(Clone, Copy)]
pub(super) enum UserSyncStage {
    UserData,
    Playlists,
    PlaybackHistory,
}

impl UserSyncStage {
    pub(super) fn phase(self) -> &'static str {
        match self {
            Self::UserData => "user_data",
            Self::Playlists => "playlist",
            Self::PlaybackHistory => "playback_history",
        }
    }

    fn module(self, summary: &mut MigrationSummary) -> &mut ModuleSummary {
        match self {
            Self::UserData => &mut summary.user_data,
            Self::Playlists => &mut summary.playlists,
            Self::PlaybackHistory => &mut summary.playback_history,
        }
    }
}

/// Shutdown can drop the sync future at any await. Keep both sets of counters
/// live and use the starting snapshot only for the per-user completion message.
pub(super) struct UserSyncProgress<'a> {
    before: ModuleSummary,
    progress: &'a mut MigrationProgress,
    stage: UserSyncStage,
    user_name: &'a str,
}

impl<'a> UserSyncProgress<'a> {
    pub(super) fn new(
        progress: &'a mut MigrationProgress,
        stage: UserSyncStage,
        user_name: &'a str,
    ) -> Self {
        Self {
            before: stage.module(&mut progress.summary).clone(),
            progress,
            stage,
            user_name,
        }
    }

    fn record_imported(&mut self, count: usize) {
        self.stage.module(&mut self.progress.summary).imported += count;
        self.progress.imported += count;
    }

    fn record_skipped(&mut self, count: usize) {
        self.stage.module(&mut self.progress.summary).skipped += count;
        self.progress.skipped += count;
    }

    fn record_deferred(&mut self, count: usize) {
        self.stage.module(&mut self.progress.summary).deferred += count;
    }

    fn record_failure_detail(
        &mut self,
        item_name: impl ToString,
        item_type: &str,
        error: &AppError,
    ) {
        self.stage.module(&mut self.progress.summary).failed += 1;
        self.progress.failed += 1;
        self.progress.record_failure_detail(
            self.stage.phase(),
            None,
            item_name,
            Some(item_type),
            None,
            error,
        );
    }

    fn record_playlist_failure(&mut self, name: &str, error: &AppError) {
        let owner = self.user_name;
        self.record_failure_detail(format_args!("{owner} / {name}"), "Playlist", error);
    }

    fn record_playback_batch(&mut self, batch: &ImportPlaybackHistoryResult) {
        self.record_imported(batch.inserted + batch.updated);
        self.record_skipped(batch.conflict_skipped);
    }

    pub(super) fn finish(mut self, result: AppResult<()>) -> AppResult<ModuleSummary> {
        // Handled item errors stay in the counters. Only a propagated stage
        // error reaches this branch and belongs to the target user.
        if let Err(error) = result {
            self.record_failure_detail(self.user_name, "User", &error);
            return Err(error);
        }
        let module = self.stage.module(&mut self.progress.summary);
        Ok(ModuleSummary {
            imported: module.imported - self.before.imported,
            linked: module.linked - self.before.linked,
            deferred: module.deferred - self.before.deferred,
            skipped: module.skipped - self.before.skipped,
            failed: module.failed - self.before.failed,
        })
    }
}

fn merge_source_user_item_states(
    existing: &mut SourceUserItemState,
    incoming: SourceUserItemState,
) {
    playstate::merge_watch_snapshot(&mut existing.watch, incoming.watch);
    let existing = &mut existing.media;
    let incoming = incoming.media;
    if existing.path.is_none() {
        existing.path = incoming.path;
    }
    if existing.series_id.is_none() {
        existing.series_id = incoming.series_id;
    }
    existing.parent_index_number = existing
        .parent_index_number
        .or(incoming.parent_index_number);
    existing.index_number = existing.index_number.or(incoming.index_number);
    if let (Some(current), Value::Object(additional)) =
        (existing.provider_ids.as_object_mut(), incoming.provider_ids)
    {
        for (key, value) in additional {
            current.entry(key).or_insert(value);
        }
    }
}

/// Imports watched status, resume positions, play counts, and favorites
/// (including favorite BoxSets) for one resolved user.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_user_data_for_user(
    state: &AppState,
    source: &SourceEmby,
    user: &ResolvedMigrationUser,
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    stats: &mut UserSyncProgress<'_>,
) -> AppResult<()> {
    let mut by_source_id: HashMap<String, SourceUserItemState> = HashMap::new();

    for kind in [
        UserStateQueryKind::Played,
        UserStateQueryKind::Resumable,
        UserStateQueryKind::Favorites,
    ] {
        let query = source.user_items_by_filter(&user.source_user_id, kind);
        let Some(items) = until_cancelled(cancel_rx, query).await.transpose()? else {
            return Ok(());
        };
        for item in items {
            by_source_id
                .entry(item.media.source_item_id.clone())
                .and_modify(|existing| merge_source_user_item_states(existing, item.clone()))
                .or_insert(item);
        }
    }

    let mut states: Vec<SourceUserItemState> = by_source_id.into_values().collect();
    states.sort_by(|a, b| a.media.source_item_id.cmp(&b.media.source_item_id));

    // Resolve all items first, then deterministically group by logical media
    // identity before slicing write batches so multiple versions of the same
    // work always aggregate inside one transaction instead of splitting across
    // arbitrary 200-item boundaries.
    let mut resolved_entries: Vec<(String, ImportedUserItemData)> =
        Vec::with_capacity(states.len());
    for chunk in states.chunks(USER_DATA_BATCH_SIZE) {
        if is_cancelled(cancel_rx) {
            return Ok(());
        }
        let descriptors: Vec<_> = chunk.iter().map(|item| item.media.clone()).collect();
        let providers =
            ensure_series_providers(source, &descriptors, &mut import_cache.series_provider_ids);
        let Some(()) = until_cancelled(cancel_rx, providers).await.transpose()? else {
            return Ok(());
        };
        let resolved = resolve_media_batch(
            state,
            source_server_id,
            &descriptors,
            mappings,
            &import_cache.source_item_targets,
            source_library_targets,
            &import_cache.series_provider_ids,
        )
        .await?;

        for (item, maybe_ref) in chunk.iter().zip(resolved) {
            let Some(media_ref) = maybe_ref else {
                stats.record_skipped(1);
                continue;
            };
            // Group by the same identity that the write transaction will verify.
            let group_key = media_ref.batch_group_key();
            // Emby Series/Season played flags are derived from child episodes;
            // only carry favorite/rating for container rows to avoid bogus playstate.
            let watch = &item.watch;
            let is_container = matches!(item.media.item_type.as_str(), "Series" | "Season");
            resolved_entries.push((
                group_key,
                ImportedUserItemData {
                    media_ref,
                    played: if is_container { false } else { watch.played },
                    play_count: if is_container { 0 } else { watch.play_count },
                    playback_position_ticks: if is_container {
                        0
                    } else {
                        watch.playback_position_ticks
                    },
                    is_favorite: watch.is_favorite,
                    last_played_date: if is_container {
                        None
                    } else {
                        watch.last_played_date
                    },
                    rating: watch.rating,
                    hide_from_resume: if is_container {
                        None
                    } else {
                        watch.hide_from_resume
                    },
                },
            ));
        }
    }

    resolved_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut idx = 0usize;
    while idx < resolved_entries.len() {
        if is_cancelled(cancel_rx) {
            state
                .invalidate_user_media_read_cache(user.target_user_id)
                .await;
            return Ok(());
        }
        let mut end = (idx + USER_DATA_BATCH_SIZE).min(resolved_entries.len());
        while end < resolved_entries.len() && resolved_entries[end].0 == resolved_entries[end - 1].0
        {
            end += 1;
        }
        let batch: Vec<ImportedUserItemData> = resolved_entries[idx..end]
            .iter()
            .map(|(_, entry)| entry.clone())
            .collect();
        let batch_stats =
            playstate::merge_imported_user_data_batch(&state.db, user.target_user_id, &batch)
                .await?;
        stats.record_imported(batch_stats.merged);
        stats.record_deferred(batch_stats.deferred);
        stats.record_skipped(batch_stats.skipped);
        idx = end;
    }

    sync_favorite_collections(
        state,
        source,
        user,
        source_server_id,
        import_cache,
        cancel_rx,
        stats,
    )
    .await
}

async fn sync_favorite_collections(
    state: &AppState,
    source: &SourceEmby,
    user: &ResolvedMigrationUser,
    source_server_id: &str,
    import_cache: &MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    stats: &mut UserSyncProgress<'_>,
) -> AppResult<()> {
    // Separate BoxSet favorite query (safe against mixed-type Emby/Linlang query semantics).
    let favorites = source.user_favorite_boxset_ids(&user.source_user_id);
    let Some(boxset_res) = until_cancelled(cancel_rx, favorites).await else {
        state
            .invalidate_user_media_read_cache(user.target_user_id)
            .await;
        return Ok(());
    };
    match boxset_res {
        Ok(boxset_ids) => {
            for source_boxset_id in boxset_ids {
                let target_collection_id = if let Some(&cid) = import_cache
                    .source_collection_targets
                    .get(&source_boxset_id)
                {
                    Some(cid)
                } else {
                    collections::id_by_source_identity(
                        &state.db,
                        source_server_id,
                        &source_boxset_id,
                    )
                    .await?
                };
                if let Some(collection_id) = target_collection_id {
                    collections::set_favorite(&state.db, user.target_user_id, collection_id, true)
                        .await?;
                    stats.record_imported(1);
                } else {
                    stats.record_skipped(1);
                }
            }
        }
        Err(error) => {
            tracing::warn!(
                user = %user.target_name,
                %error,
                "Emby migration could not load user favorite collections"
            );
            stats.record_failure_detail(&user.target_name, "User", &error);
        }
    }

    state
        .invalidate_user_media_read_cache(user.target_user_id)
        .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn sync_single_playlist_for_user(
    state: &AppState,
    source: &SourceEmby,
    user: &ResolvedMigrationUser,
    pl: &SourcePlaylistSummary,
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    replace_existing_playlists: bool,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    stats: &mut UserSyncProgress<'_>,
) -> AppResult<bool> {
    if pl
        .media_type
        .as_deref()
        .is_some_and(|mt| mt.eq_ignore_ascii_case("Audio"))
    {
        stats.record_skipped(1);
        return Ok(true);
    }

    let existing = playlists::find_by_source_identity(
        &state.db,
        user.target_user_id,
        source_server_id,
        &pl.id,
    )
    .await?;
    if existing.is_some() && !replace_existing_playlists {
        stats.record_skipped(1);
        return Ok(true);
    }

    let query = source.playlist_items(&user.source_user_id, &pl.id);
    let Some((members, malformed_members)) = until_cancelled(cancel_rx, query).await.transpose()?
    else {
        return Ok(false);
    };

    // Keep only playable video items (Movie / Episode / Video).
    let had_members = !members.is_empty();
    let descriptors: Vec<SourceMediaDescriptor> = members
        .into_iter()
        .filter(|m| matches!(m.item_type.as_str(), "Movie" | "Episode" | "Video"))
        .collect();
    if descriptors.is_empty() && malformed_members == 0 && had_members {
        // Non-video (e.g., music/photo) playlist without explicit MediaType="Audio".
        stats.record_skipped(1);
        return Ok(true);
    }
    let providers =
        ensure_series_providers(source, &descriptors, &mut import_cache.series_provider_ids);
    let Some(()) = until_cancelled(cancel_rx, providers).await.transpose()? else {
        return Ok(false);
    };
    let resolved = resolve_media_batch(
        state,
        source_server_id,
        &descriptors,
        mappings,
        &import_cache.source_item_targets,
        source_library_targets,
        &import_cache.series_provider_ids,
    )
    .await?;

    let mut refs = Vec::with_capacity(resolved.len());
    let mut unresolved = malformed_members;
    for maybe_ref in resolved {
        match maybe_ref {
            Some(r) => refs.push(r),
            None => unresolved += 1,
        }
    }

    // Never overwrite an already-imported playlist if any playable member
    // failed to resolve (or had malformed DTOs) on a re-run.
    if existing.is_some() && unresolved > 0 {
        tracing::warn!(
            user = %user.target_name,
            playlist = %pl.name,
            unresolved,
            "Refusing to overwrite existing playlist because some source items could not be resolved"
        );
        stats.record_skipped(1);
        return Ok(true);
    }

    // Avoid creating a brand-new empty playlist when every source item failed resolution.
    if existing.is_none() && (!descriptors.is_empty() || malformed_members > 0) && refs.is_empty() {
        stats.record_skipped(1);
        return Ok(true);
    }

    let media_type = pl.media_type.as_deref().or(Some("Video"));
    let outcome = playlists::upsert_imported_with_refs(
        &state.db,
        user.target_user_id,
        source_server_id,
        &pl.id,
        &pl.name,
        media_type,
        &refs,
        replace_existing_playlists,
        unresolved > 0,
    )
    .await?;
    match outcome {
        playlists::PlaylistUpsertOutcome::Created { deferred_count, .. }
        | playlists::PlaylistUpsertOutcome::Replaced { deferred_count, .. } => {
            stats.record_imported(1);
            if deferred_count > 0 {
                stats.record_deferred(1);
            }
        }
        playlists::PlaylistUpsertOutcome::SkippedExisting { .. }
        | playlists::PlaylistUpsertOutcome::PreservedIncomplete { .. } => {
            stats.record_skipped(1);
        }
    }
    Ok(true)
}

/// Imports personal video playlists for one resolved user, preserving exact
/// order and legitimate duplicates. Protects existing local playlists against
/// accidental overwrite or incomplete source fetches.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_playlists_for_user(
    state: &AppState,
    source: &SourceEmby,
    user: &ResolvedMigrationUser,
    source_server_id: &str,
    mappings: &[PathMapping],
    source_library_targets: &HashMap<String, i64>,
    replace_existing_playlists: bool,
    import_cache: &mut MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    stats: &mut UserSyncProgress<'_>,
) -> AppResult<()> {
    let query = source.user_playlists(&user.source_user_id);
    let Some(source_playlists) = until_cancelled(cancel_rx, query).await.transpose()? else {
        return Ok(());
    };

    for pl in source_playlists {
        if is_cancelled(cancel_rx) {
            return Ok(());
        }
        match sync_single_playlist_for_user(
            state,
            source,
            user,
            &pl,
            source_server_id,
            mappings,
            source_library_targets,
            replace_existing_playlists,
            import_cache,
            cancel_rx,
            stats,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                tracing::warn!(
                    user = %sanitized_display(&user.target_name, MAX_LABEL_CHARS),
                    playlist = %sanitized_display(&pl.name, MAX_LABEL_CHARS),
                    error = %sanitized_display(&error.to_string(), MAX_DETAIL_CHARS),
                    "Emby migration could not sync playlist"
                );
                stats.record_playlist_failure(&pl.name, &error);
            }
        }
    }

    Ok(())
}

pub(super) fn normalize_raw_uid(raw: &str) -> String {
    raw.trim().replace('-', "").to_ascii_lowercase()
}

pub(super) fn compute_playback_import_key(
    source_server_id: &str,
    norm_source_uid: &str,
    source_item_id: &str,
    date: &str,
    time: &str,
    occurrence: usize,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_server_id.as_bytes());
    hasher.update(b"|");
    hasher.update(norm_source_uid.as_bytes());
    hasher.update(b"|");
    hasher.update(source_item_id.as_bytes());
    hasher.update(b"|");
    hasher.update(date.as_bytes());
    hasher.update(b"|");
    hasher.update(time.as_bytes());
    hasher.update(b"|");
    hasher.update(occurrence.to_string().as_bytes());
    let digest = hasher.finalize();
    format!("emby-pr:{}", hex::encode(&digest[..24]))
}

/// Splits the closed interval `[earliest, latest]` into non-overlapping closed
/// sub-windows of at most `max_window_days` days each (oldest -> newest).
pub(super) fn split_closed_date_windows(
    earliest: NaiveDate,
    latest: NaiveDate,
    max_window_days: i64,
) -> Vec<(NaiveDate, NaiveDate)> {
    if earliest > latest {
        return Vec::new();
    }
    let step = max_window_days.max(1);
    let mut out = Vec::new();
    let mut cur = earliest;
    while cur <= latest {
        let end = (cur + ChronoDuration::days(step - 1)).min(latest);
        out.push((cur, end));
        if end >= latest {
            break;
        }
        cur = end + ChronoDuration::days(1);
    }
    out
}

fn parse_local_playback_timestamp(
    date_str: &str,
    time_str: &str,
    tz_offset_mins: i32,
) -> Option<(NaiveDate, DateTime<Utc>)> {
    let date = NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d").ok()?;
    let time = NaiveTime::parse_from_str(time_str.trim(), "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(time_str.trim(), "%H:%M"))
        .ok()?;
    let local_naive = date.and_time(time);
    let utc_dt = local_naive.and_utc() - ChronoDuration::minutes(i64::from(tz_offset_mins));
    Some((date, utc_dt))
}

fn extract_episode_series_name_fallback(item_type: &str, item_name: &str) -> Option<String> {
    if !item_type.eq_ignore_ascii_case("Episode") {
        return None;
    }
    // Emby Playback Reporting formats episodes as `<Series Name> - sXXeYY - <Episode Title>`.
    let bytes = item_name.as_bytes();
    let lower = item_name.to_ascii_lowercase();
    for (idx, _) in lower.match_indices(" - s") {
        let rest = &bytes[idx + 4..];
        let mut i = 0;
        while i < rest.len() && rest[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i < rest.len() && rest[i] == b'e' {
            let mut j = i + 1;
            while j < rest.len() && rest[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                let prefix = item_name[..idx].trim();
                if !prefix.is_empty() {
                    return Some(prefix.to_string());
                }
            }
        }
    }
    None
}

/// Imports Playback Reporting history for one resolved user across non-overlapping
/// closed date windows, using a duration-independent idempotency fingerprint.
#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_playback_history_for_user(
    state: &AppState,
    source: &SourceEmby,
    user: &ResolvedMigrationUser,
    source_server_id: &str,
    history_days: i32,
    source_tz_offset_minutes: Option<i32>,
    import_cache: &MigrationImportCache,
    cancel_rx: &mut ImportCancellation,
    stats: &mut UserSyncProgress<'_>,
) -> AppResult<()> {
    let tz_mins = source_tz_offset_minutes
        .unwrap_or_else(|| Local::now().offset().local_minus_utc() / 60)
        .clamp(-720, 840);
    let effective_days = if history_days <= 0 {
        3650
    } else {
        history_days.clamp(1, 3650)
    };
    let today_local = (Utc::now() + ChronoDuration::minutes(i64::from(tz_mins))).date_naive();
    let earliest_local = today_local - ChronoDuration::days(i64::from(effective_days - 1));
    let windows =
        split_closed_date_windows(earliest_local, today_local, PLAYBACK_HISTORY_WINDOW_DAYS);

    let norm_source_uid = normalize_raw_uid(&user.source_user_id);
    let target_uid_raw = uuid_to_raw(user.target_user_id);

    for (win_start, win_end) in windows {
        let query = source.user_playback_history_window(&norm_source_uid, win_start, win_end);
        let Some(rows) = until_cancelled(cancel_rx, query).await.transpose()? else {
            return Ok(());
        };
        if rows.is_empty() {
            continue;
        }

        // Filter to rows strictly belonging to this source user (`client.rs`
        // already clipped every sub-window row to `[win_start, win_end]`).
        let mut valid_rows: Vec<(SourcePlaybackHistoryRow, DateTime<Utc>)> = Vec::new();
        for row in rows {
            if normalize_raw_uid(&row.user_id) != norm_source_uid {
                stats.record_skipped(1);
                continue;
            }
            let Some((_, started_at)) =
                parse_local_playback_timestamp(&row.date, &row.time, tz_mins)
            else {
                stats.record_skipped(1);
                continue;
            };
            valid_rows.push((row, started_at));
        }
        if valid_rows.is_empty() {
            continue;
        }

        // Sort deterministically (including duration as stable tie-breaker for
        // identical same-second events) before assigning occurrence indices so
        // reversed response ordering on re-runs never inflates durations.
        valid_rows.sort_by(|(a, ta), (b, tb)| {
            ta.cmp(tb)
                .then_with(|| a.item_id.cmp(&b.item_id))
                .then_with(|| a.item_name.cmp(&b.item_name))
                .then_with(|| a.item_type.cmp(&b.item_type))
                .then_with(|| a.remote_address.cmp(&b.remote_address))
                .then_with(|| a.duration_secs.cmp(&b.duration_secs))
        });

        // Resolve local media metadata for any source item IDs known via this job
        // or previous `LinlangEmbyImport` markers.
        let mut marker_lookup_ids: Vec<String> = valid_rows
            .iter()
            .filter(|(r, _)| !r.item_id.is_empty())
            .map(|(r, _)| r.item_id.clone())
            .filter(|id| !import_cache.source_item_targets.contains_key(id))
            .collect();
        marker_lookup_ids.sort();
        marker_lookup_ids.dedup();
        let marker_map = items::version_candidates_by_emby_import(
            &state.db,
            source_server_id,
            &marker_lookup_ids,
        )
        .await?;

        let mut version_ids_to_load: Vec<i64> = Vec::new();
        let mut source_to_version: HashMap<String, i64> = HashMap::new();
        for (r, _) in &valid_rows {
            if r.item_id.is_empty() || source_to_version.contains_key(&r.item_id) {
                continue;
            }
            if let Some(&vid) = import_cache.source_item_targets.get(&r.item_id) {
                source_to_version.insert(r.item_id.clone(), vid);
                version_ids_to_load.push(vid);
            } else if let Some(cands) = marker_map.get(&r.item_id)
                && cands.len() == 1
            {
                let vid = cands[0].version_id;
                source_to_version.insert(r.item_id.clone(), vid);
                version_ids_to_load.push(vid);
            }
        }
        version_ids_to_load.sort_unstable();
        version_ids_to_load.dedup();
        let meta_map =
            items::playback_history_item_meta_by_versions(&state.db, &version_ids_to_load).await?;

        let mut occ_counter: HashMap<(String, String, String), usize> = HashMap::new();
        let mut entries = Vec::with_capacity(valid_rows.len());
        for (row, started_at) in valid_rows {
            let occ_key = (row.item_id.clone(), row.date.clone(), row.time.clone());
            let occ = occ_counter
                .entry(occ_key)
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let import_key = compute_playback_import_key(
                source_server_id,
                &norm_source_uid,
                &row.item_id,
                &row.date,
                &row.time,
                *occ,
            );
            let local_meta = source_to_version
                .get(&row.item_id)
                .and_then(|vid| meta_map.get(vid));
            let play_secs = row.duration_secs.max(0);
            let updated_at = started_at + ChronoDuration::seconds(i64::from(play_secs));
            let series_name = local_meta
                .and_then(|m| m.series_name.clone())
                .or_else(|| extract_episode_series_name_fallback(&row.item_type, &row.item_name));

            entries.push(ImportedPlaybackActivity {
                source_import_key: import_key,
                started_at,
                updated_at,
                user_id: user.target_user_id,
                user_id_raw: target_uid_raw.clone(),
                user_name_snapshot: user.target_name.clone(),
                item_id: local_meta.map(|m| m.item_id),
                entity_id: local_meta.map(|m| m.entity_id),
                series_id: local_meta.and_then(|m| m.series_id),
                series_name,
                item_type: row.item_type,
                item_name: row.item_name,
                playback_method: "Unknown".into(),
                remote_address: row.remote_address,
                play_duration_secs: play_secs,
            });
        }

        for chunk in entries.chunks(PLAYBACK_HISTORY_BATCH_SIZE) {
            let res = emby_db::repo::playback_reporting::insert_imported_activities_batch(
                &state.db, chunk,
            )
            .await?;
            stats.record_playback_batch(&res);
            if res.conflict_skipped > 0 {
                tracing::warn!(
                    user = %user.target_name,
                    source_user = %user.source_user_id,
                    conflict_skipped = res.conflict_skipped,
                    "Skipped imported playback history rows whose source_import_key already belongs to a different Linlang user (user mapping changed)"
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_during_next_playback_window_preserves_committed_batch() {
        let mut progress = MigrationProgress::default();
        let (shutdown, mut cancel_rx) = tokio::sync::watch::channel(None);
        let sync = async {
            let mut stats =
                UserSyncProgress::new(&mut progress, UserSyncStage::PlaybackHistory, "Ada");
            stats.record_playback_batch(&ImportPlaybackHistoryResult {
                inserted: 3,
                updated: 2,
                conflict_skipped: 1,
            });
            let _ = shutdown.send_replace(Some(CancelReason::ServerShutdown));
            let next = std::future::pending::<ImportPlaybackHistoryResult>().await;
            stats.record_playback_batch(&next);
            stats.finish(Ok(()))
        };

        assert!(until_cancelled(&mut cancel_rx, sync).await.is_none());
        progress.cancel(CancelReason::ServerShutdown);
        let history = &progress.summary.playback_history;
        assert_eq!((history.imported, history.skipped), (5, 1));
        assert_eq!((progress.imported, progress.skipped), (5, 1));
        assert_eq!((progress.failed, progress.processed), (0, 0));
    }

    #[test]
    fn user_sync_completion_reports_only_this_user_without_recounting() -> AppResult<()> {
        let mut progress = MigrationProgress::default();
        let mut first = UserSyncProgress::new(&mut progress, UserSyncStage::Playlists, "Ada");
        first.record_imported(3);
        first.record_skipped(2);
        let error = AppError::BadGateway("playlist unavailable".into());
        first.record_playlist_failure("Weekend", &error);
        assert_eq!(first.finish(Ok(()))?.failed, 1);
        assert_eq!(progress.summary.failures.len(), 1);
        let failure = &progress.summary.failures[0];
        assert_eq!(failure.stage, "playlist");
        assert_eq!(failure.item_name, "Ada / Weekend");
        assert_eq!(failure.item_type.as_deref(), Some("Playlist"));

        let mut second = UserSyncProgress::new(&mut progress, UserSyncStage::Playlists, "Bo");
        second.record_imported(1);
        second.record_deferred(1);
        second.record_skipped(1);
        let delta = second.finish(Ok(()))?;
        assert_eq!((delta.imported, delta.deferred), (1, 1));
        assert_eq!((delta.skipped, delta.failed), (1, 0));
        let playlists = &progress.summary.playlists;
        assert_eq!((playlists.imported, playlists.deferred), (4, 1));
        assert_eq!((playlists.skipped, playlists.failed), (3, 1));
        assert_eq!(progress.imported, 4);
        assert_eq!((progress.skipped, progress.failed), (3, 1));
        Ok(())
    }

    #[test]
    fn failed_user_sync_keeps_prior_writes_and_counts_the_error_once() {
        for (stage, expected) in [
            (UserSyncStage::UserData, "user_data"),
            (UserSyncStage::Playlists, "playlist"),
            (UserSyncStage::PlaybackHistory, "playback_history"),
        ] {
            let mut progress = MigrationProgress::default();
            let mut stats = UserSyncProgress::new(&mut progress, stage, "Ada");
            stats.record_imported(2);
            let error = AppError::ValidationError("source unavailable api_key=secret".into());
            assert!(stats.finish(Err(error)).is_err());
            let data = stage.module(&mut progress.summary);
            assert_eq!((data.imported, data.failed), (2, 1));
            assert_eq!((progress.imported, progress.failed), (2, 1));
            assert_eq!(progress.summary.failures.len(), 1);
            let failure = &progress.summary.failures[0];
            assert_eq!(failure.stage, expected);
            assert_eq!(failure.item_name, "Ada");
            assert_eq!(failure.item_type.as_deref(), Some("User"));
            assert!(failure.library_name.is_none() && failure.path.is_none());
            assert!(failure.error.contains("source unavailable"));
            assert!(!failure.error.contains("secret"));
        }
    }

    #[test]
    fn playlist_errors_share_the_job_failure_limit() -> AppResult<()> {
        let mut progress = MigrationProgress::default();
        let error = AppError::BadGateway("invalid response".into());
        progress.record_failure_detail("user", None, "Bo", Some("User"), None, &error);
        let mut stats = UserSyncProgress::new(&mut progress, UserSyncStage::Playlists, "Ada");
        for _ in 0..MAX_RECORDED_FAILURES {
            stats.record_playlist_failure("Weekend", &error);
        }
        assert_eq!(stats.finish(Ok(()))?.failed, MAX_RECORDED_FAILURES);
        assert_eq!(progress.summary.failures.len(), MAX_RECORDED_FAILURES);
        assert_eq!(progress.summary.failures_truncated, 1);
        Ok(())
    }

    #[test]
    fn closed_date_windows_do_not_overlap_or_skip_days() -> Result<(), chrono::ParseError> {
        let start = "2026-01-01".parse::<NaiveDate>()?;
        let end = "2026-07-01".parse::<NaiveDate>()?;
        let windows = split_closed_date_windows(start, end, 90);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].0, start);
        assert_eq!(windows.last().map(|window| window.1), Some(end));
        for pair in windows.windows(2) {
            assert_eq!(
                pair[0].1 + ChronoDuration::days(1),
                pair[1].0,
                "adjacent windows must touch with zero overlap and zero gap"
            );
        }
        Ok(())
    }

    #[test]
    fn playback_import_key_is_independent_of_duration_and_distinguishes_same_second_occurrences() {
        let k0 = compute_playback_import_key("srv1", "u1", "42", "2026-12-22", "20:00:00", 0);
        let k0_repeat =
            compute_playback_import_key("srv1", "u1", "42", "2026-12-22", "20:00:00", 0);
        let k1 = compute_playback_import_key("srv1", "u1", "42", "2026-12-22", "20:00:00", 1);
        assert_eq!(k0, k0_repeat);
        assert_ne!(k0, k1);
        assert!(k0.starts_with("emby-pr:"));
    }

    #[test]
    fn episode_series_fallback_handles_hyphenated_titles() {
        assert_eq!(
            extract_episode_series_name_fallback(
                "Episode",
                "Star Wars - The Clone Wars - s01e02 - Ambush"
            )
            .as_deref(),
            Some("Star Wars - The Clone Wars")
        );
        assert_eq!(
            extract_episode_series_name_fallback("Movie", "Star Wars - Episode IV"),
            None
        );
    }

    #[test]
    fn filter_merge_retains_episode_identity_from_both_responses() {
        let mut played = SourceUserItemState {
            media: SourceMediaDescriptor {
                source_item_id: "episode".into(),
                item_type: "Episode".into(),
                path: None,
                provider_ids: json!({"Tvdb": "17"}),
                series_id: None,
                parent_index_number: None,
                index_number: Some(1),
            },
            watch: playstate::WatchStateSnapshot {
                played: true,
                play_count: 3,
                playback_position_ticks: 0,
                is_favorite: false,
                last_played_date: None,
                rating: None,
                hide_from_resume: None,
            },
        };
        let favorite = SourceUserItemState {
            media: SourceMediaDescriptor {
                provider_ids: json!({"Tmdb": "42", "Tvdb": "99"}),
                path: Some("episode.mkv".into()),
                series_id: Some("series".into()),
                parent_index_number: Some(0),
                index_number: None,
                ..played.media.clone()
            },
            watch: playstate::WatchStateSnapshot {
                played: false,
                play_count: 0,
                is_favorite: true,
                ..played.watch.clone()
            },
        };
        merge_source_user_item_states(&mut played, favorite);
        let descriptor = &played.media;
        assert_eq!(descriptor.path.as_deref(), Some("episode.mkv"));
        assert_eq!(descriptor.series_id.as_deref(), Some("series"));
        assert_eq!(descriptor.parent_index_number, Some(0));
        assert_eq!(descriptor.index_number, Some(1));
        assert_eq!(descriptor.provider_ids, json!({"Tvdb": "17", "Tmdb": "42"}));
        assert!(played.watch.played && played.watch.is_favorite);
    }

    fn movie_state(watch: playstate::WatchStateSnapshot) -> SourceUserItemState {
        SourceUserItemState {
            media: SourceMediaDescriptor {
                source_item_id: "m1".into(),
                item_type: "Movie".into(),
                path: None,
                provider_ids: json!({ "Tmdb": "42" }),
                series_id: None,
                parent_index_number: None,
                index_number: None,
            },
            watch,
        }
    }

    #[test]
    fn merge_source_user_item_states_keeps_newer_rewatch_unplayed_not_played_true() {
        let t1 = Utc::now() - ChronoDuration::hours(2);
        let t2 = Utc::now() - ChronoDuration::hours(1);
        let mut played_snapshot = movie_state(playstate::WatchStateSnapshot {
            played: true,
            play_count: 1,
            playback_position_ticks: 0,
            is_favorite: false,
            last_played_date: Some(t1),
            rating: None,
            hide_from_resume: None,
        });
        let newer_rewatch = movie_state(playstate::WatchStateSnapshot {
            played: false,
            play_count: 1,
            playback_position_ticks: 5_000,
            is_favorite: true,
            last_played_date: Some(t2),
            ..played_snapshot.watch.clone()
        });
        merge_source_user_item_states(&mut played_snapshot, newer_rewatch);
        assert!(
            !played_snapshot.watch.played,
            "newer rewatch snapshot must keep played=false so Linlang resume query shows it"
        );
        assert_eq!(played_snapshot.watch.playback_position_ticks, 5_000);
        assert_eq!(played_snapshot.watch.last_played_date, Some(t2));
        assert!(played_snapshot.watch.is_favorite);
        assert_eq!(played_snapshot.watch.play_count, 1);
    }

    #[test]
    fn merge_source_user_item_states_clears_stale_position_when_newer_played_arrives() {
        let t1 = Utc::now() - ChronoDuration::hours(2);
        let t2 = Utc::now() - ChronoDuration::hours(1);
        let mut resume_snapshot = movie_state(playstate::WatchStateSnapshot {
            played: false,
            play_count: 0,
            playback_position_ticks: 5_000,
            is_favorite: false,
            last_played_date: Some(t1),
            rating: None,
            hide_from_resume: None,
        });
        let newer_finished = movie_state(playstate::WatchStateSnapshot {
            played: true,
            play_count: 1,
            playback_position_ticks: 0,
            is_favorite: false,
            last_played_date: Some(t2),
            ..resume_snapshot.watch.clone()
        });
        merge_source_user_item_states(&mut resume_snapshot, newer_finished);
        assert!(resume_snapshot.watch.played);
        assert_eq!(
            resume_snapshot.watch.playback_position_ticks, 0,
            "newer completed watch must clear stale resume position"
        );
        assert_eq!(resume_snapshot.watch.last_played_date, Some(t2));
        assert_eq!(resume_snapshot.watch.play_count, 1);
    }

    #[test]
    fn merge_source_user_item_states_uses_higher_play_count_tiebreaker_before_mutating() {
        let ts = Utc::now() - ChronoDuration::hours(1);
        let mut existing = movie_state(playstate::WatchStateSnapshot {
            played: true,
            play_count: 1,
            playback_position_ticks: 0,
            is_favorite: false,
            last_played_date: Some(ts),
            rating: None,
            hide_from_resume: Some(false),
        });
        let incoming = movie_state(playstate::WatchStateSnapshot {
            play_count: 3,
            hide_from_resume: Some(true),
            ..existing.watch.clone()
        });
        merge_source_user_item_states(&mut existing, incoming);
        assert_eq!(existing.watch.play_count, 3);
        assert_eq!(
            existing.watch.hide_from_resume,
            Some(true),
            "equal-timestamp higher play_count snapshot must win tie-break before play_count is mutated to max"
        );
    }
}
