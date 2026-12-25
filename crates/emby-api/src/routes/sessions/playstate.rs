use super::*;
use crate::routes::streaming::clouddrive_local_media_path;
use crate::routes::users::{parse_user_uuid, require_user_scope};
use crate::state::{PlaybackRuntimeSnapshot, PlaybackTarget};
use axum::routing::MethodRouter;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use emby_core::playback_reporting::PlaybackReportingEvent;
use std::sync::{Arc, LazyLock, Weak};

const REPORTED_HEARTBEAT_CACHE_LIMIT: usize = 16_384;
const SCROBBLE_SEEK_THRESHOLD_TICKS: i64 = 30 * 10_000_000;
const SCROBBLE_KEEPALIVE_INTERVAL: chrono::Duration = chrono::Duration::minutes(15);

#[derive(Clone)]
struct ReportedHeartbeatState {
    owner: Weak<emby_media::transcode::TranscodeManager>,
    item_id: i64,
    play_session_id: Option<String>,
    last_paused: Option<bool>,
    last_play_method: Option<String>,
}

static REPORTED_HEARTBEAT_STATES: LazyLock<DashMap<(usize, String), ReportedHeartbeatState>> =
    LazyLock::new(DashMap::new);

fn heartbeat_state_key(state: &ApiState, session_id: &str) -> (usize, String) {
    (
        Arc::as_ptr(&state.transcode_manager) as usize,
        session_id.to_owned(),
    )
}

fn prune_reported_heartbeat_states_if_needed() {
    if REPORTED_HEARTBEAT_STATES.len() >= REPORTED_HEARTBEAT_CACHE_LIMIT {
        REPORTED_HEARTBEAT_STATES.retain(|_, entry| entry.owner.strong_count() > 0);
        if REPORTED_HEARTBEAT_STATES.len() >= REPORTED_HEARTBEAT_CACHE_LIMIT {
            REPORTED_HEARTBEAT_STATES.clear();
        }
    }
}

fn record_initial_heartbeat_state(
    state: &ApiState,
    session_id: &str,
    item_id: i64,
    play_session_id: Option<&str>,
    is_paused: Option<bool>,
    play_method: Option<&str>,
) {
    prune_reported_heartbeat_states_if_needed();
    REPORTED_HEARTBEAT_STATES.insert(
        heartbeat_state_key(state, session_id),
        ReportedHeartbeatState {
            owner: Arc::downgrade(&state.transcode_manager),
            item_id,
            play_session_id: play_session_id.map(str::to_owned),
            last_paused: Some(is_paused.unwrap_or(false)),
            last_play_method: play_method.map(str::to_owned),
        },
    );
}

fn clear_reported_heartbeat_state(state: &ApiState, session_id: &str) {
    REPORTED_HEARTBEAT_STATES.remove(&heartbeat_state_key(state, session_id));
}

fn compute_heartbeat_deltas(
    last_paused: &mut Option<bool>,
    last_play_method: &mut Option<String>,
    current_paused: Option<bool>,
    current_play_method: Option<String>,
) -> (Option<bool>, Option<String>) {
    let delta_paused = match current_paused {
        Some(paused) if *last_paused != Some(paused) => {
            *last_paused = Some(paused);
            Some(paused)
        }
        _ => None,
    };
    let delta_method = match current_play_method {
        Some(method) if last_play_method.as_deref() != Some(method.as_str()) => {
            *last_play_method = Some(method.clone());
            Some(method)
        }
        _ => None,
    };
    (delta_paused, delta_method)
}

fn next_progress_heartbeat_deltas(
    state: &ApiState,
    session_id: &str,
    item_id: i64,
    play_session_id: Option<&str>,
    current_paused: Option<bool>,
    current_play_method: Option<String>,
) -> (Option<bool>, Option<String>) {
    let key = heartbeat_state_key(state, session_id);
    if let Some(mut entry) = REPORTED_HEARTBEAT_STATES.get_mut(&key)
        && entry.owner.strong_count() > 0
        && entry.item_id == item_id
        && entry.play_session_id.as_deref() == play_session_id
    {
        let entry = entry.value_mut();
        return compute_heartbeat_deltas(
            &mut entry.last_paused,
            &mut entry.last_play_method,
            current_paused,
            current_play_method,
        );
    }

    prune_reported_heartbeat_states_if_needed();
    REPORTED_HEARTBEAT_STATES.insert(
        key,
        ReportedHeartbeatState {
            owner: Arc::downgrade(&state.transcode_manager),
            item_id,
            play_session_id: play_session_id.map(str::to_owned),
            last_paused: Some(current_paused.unwrap_or(false)),
            last_play_method: current_play_method.clone(),
        },
    );
    (current_paused, current_play_method)
}

async fn extract_request_ip(
    state: &ApiState,
    headers: &axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Option<String> {
    let peer_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    crate::routes::access::resolve_request_ip_string(state, headers, peer_ip).await
}

fn extract_request_device_name(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("X-Emby-Device-Name")
        .or_else(|| headers.get("X-MediaBrowser-Device-Name"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| crate::middleware::auth::parse_emby_auth_headers(headers).device)
}

fn resolve_reporting_play_method(
    state: &ApiState,
    reported: Option<&emby_dto::enums::PlayMethod>,
    play_session_id: Option<&str>,
    device_id: &str,
    item_id: Option<i64>,
) -> Option<String> {
    if let Some(method) = reported {
        let label = match method {
            emby_dto::enums::PlayMethod::DirectPlay => "DirectPlay",
            emby_dto::enums::PlayMethod::DirectStream => "DirectStream",
            emby_dto::enums::PlayMethod::Transcode => "Transcode",
        };
        return Some(label.to_string());
    }
    let item_str = item_id.map(|id| id.to_string());
    state
        .transcode_manager
        .active_play_method(play_session_id, device_id, item_str.as_deref())
        .map(ToString::to_string)
}

pub(super) fn playback_user_id(
    auth: &AuthenticatedUser,
    requested_user_id: Option<&str>,
) -> AppResult<Option<Uuid>> {
    if let Some(user_id) = requested_user_id.map(parse_user_uuid).transpose()? {
        require_user_scope(auth, user_id, "update")?;
        return Ok(Some(user_id));
    }
    Ok((auth.user_id != Uuid::nil()).then_some(auth.user_id))
}

async fn resolve_playback_media_item(
    state: &ApiState,
    playback_user: Option<Uuid>,
    item_id: i64,
    media_source_id: Option<&str>,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    let item = if let Some(user_id) = playback_user {
        require_item_access(state, user_id, item_id).await?
    } else {
        match emby_db::repo::items::get_by_id(&state.db, item_id).await? {
            Some(item) => item,
            None => return Ok(None),
        }
    };
    let Some(ms_id) = media_source_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(Some(item));
    };
    // Resolve the exact physical version when MediaSourceId matches a sibling
    // version of this entity in the same library (either `mediasource_<id>` /
    // `media_sources[*].Id` or a direct decimal version ID). Fall back to the
    // authorized item rather than rejecting playback reports from clients that
    // send opaque or stale MediaSourceId values.
    if let Some(source_item) =
        emby_db::repo::items::get_by_entity_media_source_id(&state.db, item.entity_id, ms_id)
            .await?
        && source_item.library_id == item.library_id
    {
        return Ok(Some(source_item));
    }
    let alt_version = if let Some(alt_id) = parse_media_id(ms_id) {
        emby_db::repo::items::get_by_id(&state.db, alt_id).await?
    } else {
        None
    };
    if let Some(source_item) = alt_version
        && source_item.entity_id == item.entity_id
        && source_item.library_id == item.library_id
    {
        return Ok(Some(source_item));
    }
    Ok(Some(item))
}

#[derive(Default)]
struct PlaybackClient {
    remote_ip: Option<String>,
    device_name: Option<String>,
}

impl PlaybackClient {
    async fn from_request(
        state: &ApiState,
        headers: &HeaderMap,
        connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ) -> Self {
        Self {
            remote_ip: extract_request_ip(state, headers, connect_info).await,
            device_name: extract_request_device_name(headers),
        }
    }
}

/// Only a new Start may reassign an active instance. An administrator can
/// omit the delegated user on continuations, including an empty Stop.
fn bind_playback_user(
    target: &mut PlaybackTarget,
    kind: PlaybackReportKind,
    user: Option<Uuid>,
    inherit: bool,
) -> AppResult<Option<Uuid>> {
    if kind == PlaybackReportKind::Start {
        target.cached = target
            .cached
            .take()
            .filter(|active| active.playback_user() == user && !active.completed);
        return Ok(user);
    }
    match &target.cached {
        None => Ok(user),
        Some(active) if inherit || active.playback_user() == user => Ok(active.playback_user()),
        Some(_) => Err(AppError::NotFound("Playback session not found".into())),
    }
}

/// Refreshing the physical version never resets instance-level state such
/// as completion delivery or the last resume point.
async fn resolve_runtime(
    state: &ApiState,
    user_id: Option<Uuid>,
    target: PlaybackTarget,
    report: &PlaybackProgressInfo,
    reauthorize: bool,
) -> AppResult<PlaybackRuntimeSnapshot> {
    let PlaybackTarget { item_id, cached } = target;
    let source = report
        .media_source_id
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let reuse = cached.as_ref().is_some_and(|snapshot| {
        source.is_none_or(|id| snapshot.media_source_id.as_deref() == Some(id))
    });
    let mut runtime = cached.unwrap_or_else(|| PlaybackRuntimeSnapshot {
        user_id: user_id.unwrap_or_default(),
        ..Default::default()
    });
    if !reuse {
        let item = resolve_playback_media_item(state, user_id, item_id, source).await?;
        runtime.item_id = item_id;
        runtime.resolved_item_id = item.as_ref().map_or(item_id, |row| row.id);
        runtime.series_id = item.as_ref().and_then(|row| row.series_id);
        runtime.run_time_ticks = item.as_ref().and_then(|row| row.run_time_ticks);
        runtime.library_id = item.as_ref().map(|row| row.library_id);
        runtime.item_path = item.as_ref().and_then(clouddrive_local_media_path);
        runtime.media_source_id = source.map(str::to_owned);
        runtime.last_audio_stream_index = None;
        runtime.last_subtitle_stream_index = None;
    } else if reauthorize && let Some(user_id) = user_id {
        require_item_access(state, user_id, item_id).await?;
    }
    runtime.play_session_id = runtime
        .play_session_id
        .or_else(|| report.play_session_id.clone());
    Ok(runtime)
}

async fn apply_playback_started(
    state: &ApiState,
    auth: &AuthenticatedUser,
    mut runtime: PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    client: PlaybackClient,
    occurred_at: DateTime<Utc>,
) -> AppResult<()> {
    let playback_user = runtime.playback_user();
    let item_id = runtime.item_id;
    let position_ticks = report.position_ticks;
    emby_db::repo::sessions::update_now_playing(
        &state.db,
        &auth.session_id,
        Some(item_id),
        position_ticks,
    )
    .await?;
    if let Some(user_id) = playback_user {
        emby_db::repo::playstate::record_playback_started(&state.db, user_id, item_id, occurred_at)
            .await?;
        state.invalidate_user_media_read_cache(user_id).await;
        activity::record_playback_event(state, auth, user_id, item_id, true).await?;
    }
    let resolved_item_id = runtime.resolved_item_id;
    let item_runtime = runtime.run_time_ticks;
    let item_library_id = runtime.library_id;
    let item_path = runtime.item_path.clone();
    let play_method = resolve_reporting_play_method(
        state,
        report.play_method.as_ref(),
        report.play_session_id.as_deref(),
        &auth.device_id,
        Some(resolved_item_id),
    );
    if let Some(user_id) = playback_user {
        maybe_remember_track_selections(state, user_id, &mut runtime, report).await;
    }
    runtime.accept_position(position_ticks, occurred_at);
    runtime.last_scrobble_report = Some((
        position_ticks.unwrap_or(0).max(0),
        occurred_at,
        effective_is_paused(report).unwrap_or(false),
    ));
    state.cache_playback_runtime(&auth.session_id, runtime);
    update_playback_runtime_state(state, &auth.session_id, report, true).await?;
    state.invalidate_active_sessions_snapshot();
    trigger_clouddrive_prefetch_start(
        state,
        &auth.session_id,
        report.play_session_id.clone(),
        item_path,
    );
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
            kind: emby_core::webhook::PlaybackWebhookKind::Start,
            user_id: playback_user,
            item_id: resolved_item_id,
            library_id: item_library_id,
            session_id: auth.session_id.clone(),
            device_id: auth.device_id.clone(),
            position_ticks,
            played_to_completion: false,
            play_session_id: report.play_session_id.clone(),
            media_source_id: report.media_source_id.clone(),
        });
    if let Some(user_id) = playback_user {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Start,
                user_id,
                item_id: resolved_item_id,
                library_id: item_library_id,
                session_id: auth.session_id.clone(),
                play_session_id: report.play_session_id.clone(),
                position_ticks,
                run_time_ticks: item_runtime,
                played_to_completion: false,
            });
        let reported_paused = effective_is_paused(report);
        record_initial_heartbeat_state(
            state,
            &auth.session_id,
            resolved_item_id,
            report.play_session_id.as_deref(),
            reported_paused,
            play_method.as_deref(),
        );
        state
            .inner
            .emit_playback_reporting(PlaybackReportingEvent::Start {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id: item_id,
                item_id: resolved_item_id,
                play_session_id: report.play_session_id.clone(),
                play_method,
                is_paused: reported_paused,
                client_name: auth.client_name.clone(),
                device_id: auth.device_id.clone(),
                device_name: client.device_name,
                remote_address: client.remote_ip,
                occurred_at,
            });
    }
    Ok(())
}

fn update_scrobble_progress_decision(
    last_scrobble_report: &mut Option<(i64, DateTime<Utc>, bool)>,
    position_ticks: Option<i64>,
    is_paused: bool,
    occurred_at: DateTime<Utc>,
    starting: bool,
) -> bool {
    if is_paused {
        return false;
    }
    let Some(current_ticks) = position_ticks.map(|t| t.max(0)) else {
        return false;
    };
    match *last_scrobble_report {
        None => {
            *last_scrobble_report = Some((current_ticks, occurred_at, false));
            starting
        }
        Some((prev_ticks, prev_at, prev_paused)) => {
            let elapsed_ms = (occurred_at - prev_at).num_milliseconds().max(0);
            let expected_ticks = if prev_paused {
                prev_ticks
            } else {
                prev_ticks.saturating_add(elapsed_ms.saturating_mul(10_000))
            };
            let is_seek =
                current_ticks.abs_diff(expected_ticks) > SCROBBLE_SEEK_THRESHOLD_TICKS as u64;
            let is_keepalive = (occurred_at - prev_at) >= SCROBBLE_KEEPALIVE_INTERVAL;
            if is_seek || is_keepalive {
                *last_scrobble_report = Some((current_ticks, occurred_at, false));
                true
            } else {
                false
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_progress_runtime_and_events(
    state: &ApiState,
    auth: &AuthenticatedUser,
    runtime: &mut PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    client: PlaybackClient,
    occurred_at: DateTime<Utc>,
    starting: bool,
    track_changed: bool,
) -> AppResult<()> {
    let playback_user = runtime.playback_user();
    let item_id = runtime.resolved_item_id;
    let prev_caps = state.cached_session_capabilities(&auth.session_id);
    let pause_transition =
        update_playback_runtime_state(state, &auth.session_id, report, false).await?;
    let caps_or_queue_changed = match (
        prev_caps,
        state.cached_session_capabilities(&auth.session_id),
    ) {
        (Some(before), Some(after)) => before != after,
        (None, Some(_)) => true,
        _ => {
            play_queue_from_report(report, false).is_some()
                || report
                    .playlist_item_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
        }
    };
    // Always emit a PlaybackReporting progress heartbeat (independent of
    // pause transitions or scrobble state) so continuous uninterrupted playback
    // stays fresh past the 2-minute staleness threshold. Unchanged `(is_paused,
    // play_method)` values are sent as `None` so `PlaybackReportingQueue` can
    // coalesce trailing plain heartbeats in O(1).
    if let Some(user_id) = playback_user {
        let resolved_play_method = resolve_reporting_play_method(
            state,
            report.play_method.as_ref(),
            report.play_session_id.as_deref(),
            &auth.device_id,
            Some(item_id),
        );
        let (delta_paused, delta_play_method) = next_progress_heartbeat_deltas(
            state,
            &auth.session_id,
            item_id,
            report.play_session_id.as_deref(),
            effective_is_paused(report),
            resolved_play_method,
        );
        state
            .inner
            .emit_playback_reporting(PlaybackReportingEvent::Progress {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id: Some(runtime.item_id),
                item_id: Some(item_id),
                first_occurred_at: occurred_at,
                play_session_id: report.play_session_id.clone(),
                play_method: delta_play_method,
                is_paused: delta_paused,
                client_name: auth.client_name.clone(),
                device_id: auth.device_id.clone(),
                device_name: client.device_name,
                remote_address: client.remote_ip,
                occurred_at,
            });
    }
    if let Some(transition) = pause_transition {
        let kind = match transition {
            PauseTransition::Paused => emby_core::webhook::PlaybackWebhookKind::Pause,
            PauseTransition::Unpaused => emby_core::webhook::PlaybackWebhookKind::Unpause,
        };
        state
            .inner
            .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
                kind,
                user_id: playback_user,
                item_id,
                library_id: runtime.library_id,
                session_id: auth.session_id.clone(),
                device_id: auth.device_id.clone(),
                position_ticks: report.position_ticks,
                played_to_completion: report.played_to_completion.unwrap_or(false),
                play_session_id: report.play_session_id.clone(),
                media_source_id: report.media_source_id.clone(),
            });
        if let Some(user_id) = playback_user
            && !runtime.completed
        {
            runtime.last_scrobble_report = Some((
                report.position_ticks.unwrap_or(0).max(0),
                occurred_at,
                matches!(transition, PauseTransition::Paused),
            ));
            let scrobble_kind = match transition {
                PauseTransition::Paused => emby_core::scrobble::ScrobblePlaybackKind::Pause,
                PauseTransition::Unpaused => emby_core::scrobble::ScrobblePlaybackKind::Unpause,
            };
            state
                .inner
                .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                    kind: scrobble_kind,
                    user_id,
                    item_id,
                    library_id: runtime.library_id,
                    session_id: auth.session_id.clone(),
                    play_session_id: report.play_session_id.clone(),
                    position_ticks: report.position_ticks,
                    run_time_ticks: runtime.run_time_ticks,
                    played_to_completion: report.played_to_completion.unwrap_or(false),
                });
        }
    } else if let Some(user_id) = playback_user
        && !runtime.completed
        && update_scrobble_progress_decision(
            &mut runtime.last_scrobble_report,
            report.position_ticks,
            effective_is_paused(report).unwrap_or(false),
            occurred_at,
            starting,
        )
    {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Progress,
                user_id,
                item_id,
                library_id: runtime.library_id,
                session_id: auth.session_id.clone(),
                play_session_id: report.play_session_id.clone(),
                position_ticks: report.position_ticks,
                run_time_ticks: runtime.run_time_ticks,
                played_to_completion: false,
            });
    }
    if starting || pause_transition.is_some() || track_changed || caps_or_queue_changed {
        state.invalidate_active_sessions_snapshot();
    }
    Ok(())
}

async fn apply_playback_stopped(
    state: &ApiState,
    auth: &AuthenticatedUser,
    mut runtime: PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    occurred_at: DateTime<Utc>,
) -> AppResult<()> {
    let playback_user = runtime.playback_user();
    let item_id = runtime.item_id;
    if let Some(user_id) = playback_user {
        maybe_remember_track_selections(state, user_id, &mut runtime, report).await;
    }
    // A cached seek is the original observation, even if Stop arrives after
    // a manual reset. An explicit completion is a new observation.
    let (position_ticks, reported_at) = match (report.position_ticks, report.played_to_completion) {
        (None, None | Some(false)) => runtime
            .last_position
            .map_or((None, occurred_at), |(ticks, at)| (Some(ticks), at)),
        (position, _) => (position, occurred_at),
    };
    // The asynchronous writer only accepts positions for the active item.
    // Commit the final position before clearing that predicate.
    if !runtime.completed
        && let Some(user_id) = playback_user
    {
        emby_db::repo::playstate::record_playback_progress(
            &state.db,
            user_id,
            item_id,
            position_ticks.unwrap_or(0),
            runtime.run_time_ticks,
            report.played_to_completion,
            reported_at,
        )
        .await?;
        state.invalidate_user_media_read_cache(user_id).await;
    }
    if let Some(user_id) = playback_user {
        activity::record_playback_event(state, auth, user_id, item_id, false).await?;
    }
    if emby_db::repo::sessions::clear_now_playing_if_matches(
        &state.db,
        &auth.session_id,
        Some(item_id),
    )
    .await?
    {
        update_session_runtime_state(state, &auth.session_id, |session_state| {
            session_state.remove(PLAY_QUEUE_STATE_KEY);
            session_state.remove(PLAYER_STATE_KEY);
            session_state.remove(CURRENT_PLAYLIST_ITEM_ID_KEY);
        })
        .await?;
    }

    // No fallible persistence remains. A retry before this point still sees
    // the same item, version, position and completion flag.
    state.finish_playback_runtime(&auth.session_id, item_id, runtime.play_session_id.clone());
    clear_reported_heartbeat_state(state, &auth.session_id);
    state.invalidate_active_sessions_snapshot();
    if let Some(play_session_id) = runtime.play_session_id.as_deref() {
        state
            .transcode_manager
            .stop_for_device(play_session_id, &auth.device_id)
            .await;
    }
    trigger_clouddrive_prefetch_stopped(
        state,
        &auth.session_id,
        runtime.play_session_id.clone(),
        runtime.item_path,
    );
    let played_to_completion = runtime.completed
        || emby_db::repo::playstate::is_played_to_completion(
            position_ticks.unwrap_or(0),
            runtime.run_time_ticks,
            report.played_to_completion,
        );
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
            kind: emby_core::webhook::PlaybackWebhookKind::Stop,
            user_id: playback_user,
            item_id: runtime.resolved_item_id,
            library_id: runtime.library_id,
            session_id: auth.session_id.clone(),
            device_id: auth.device_id.clone(),
            position_ticks,
            played_to_completion,
            play_session_id: runtime.play_session_id.clone(),
            media_source_id: report.media_source_id.clone(),
        });
    if let Some(user_id) = playback_user {
        state
            .inner
            .emit_playback_reporting(PlaybackReportingEvent::Stop {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id: Some(item_id),
                item_id: Some(runtime.resolved_item_id),
                play_session_id: runtime.play_session_id.clone(),
                occurred_at,
            });
    }
    if !runtime.completed
        && let Some(user_id) = playback_user
    {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                user_id,
                item_id: runtime.resolved_item_id,
                library_id: runtime.library_id,
                session_id: auth.session_id.clone(),
                play_session_id: runtime.play_session_id,
                position_ticks,
                run_time_ticks: runtime.run_time_ticks,
                played_to_completion,
            });
    }
    Ok(())
}

fn queue_progress(state: &ApiState, update: PlaybackProgressUpdate) {
    use tokio::sync::mpsc::error::TrySendError;

    match state.playback_progress_tx.try_send(update) {
        Ok(()) => {}
        Err(TrySendError::Full(update)) => {
            tracing::debug!(session_id = %update.session_id, "playback progress queue full");
        }
        Err(TrySendError::Closed(update)) => {
            tracing::warn!(
                session_id = %update.session_id,
                "playback progress worker channel closed"
            );
        }
    }
}

async fn persist_playback_progress(
    state: &ApiState,
    auth: &AuthenticatedUser,
    runtime: &mut PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    occurred_at: DateTime<Utc>,
    legacy: bool,
    starting: bool,
) -> AppResult<()> {
    // A terminal instance can still send heartbeats while the player closes.
    // Never queue another resume write or replay the completion.
    if runtime.completed {
        return Ok(());
    }
    let pos = report.position_ticks.unwrap_or(0);
    let completed = emby_db::repo::playstate::is_played_to_completion(
        pos,
        runtime.run_time_ticks,
        report.played_to_completion,
    );
    // The batch writer requires sessions.user_id to match the playback user.
    // Delegated reports must persist directly, just like legacy reports.
    let direct = legacy || (pos > 0 && runtime.user_id != auth.user_id);
    if direct || starting {
        emby_db::repo::sessions::update_now_playing(
            &state.db,
            &auth.session_id,
            Some(runtime.item_id),
            report.position_ticks,
        )
        .await?;
    }
    // Completion is durable even if the lossy position channel is full.
    if (direct || completed)
        && let Some(user_id) = runtime.playback_user()
    {
        emby_db::repo::playstate::record_playback_progress(
            &state.db,
            user_id,
            runtime.item_id,
            pos,
            runtime.run_time_ticks,
            report.played_to_completion,
            occurred_at,
        )
        .await?;
        state.invalidate_user_media_read_cache(user_id).await;
    } else if pos > 0 {
        queue_progress(
            state,
            PlaybackProgressUpdate {
                session_id: auth.session_id.clone(),
                user_id: runtime.user_id,
                item_id: runtime.item_id,
                position_ticks: pos,
                run_time_ticks: runtime.run_time_ticks,
                played_to_completion: report.played_to_completion,
                reported_at: occurred_at,
            },
        );
    }

    runtime.accept_position(report.position_ticks, occurred_at);
    if completed
        && runtime.complete()
        && let Some(user_id) = runtime.playback_user()
    {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                user_id,
                item_id: runtime.resolved_item_id,
                library_id: runtime.library_id,
                session_id: auth.session_id.clone(),
                play_session_id: runtime.play_session_id.clone(),
                position_ticks: report.position_ticks,
                run_time_ticks: runtime.run_time_ticks,
                played_to_completion: true,
            });
    }
    trigger_clouddrive_prefetch_progress(
        state,
        &auth.session_id,
        runtime.play_session_id.clone(),
        runtime.item_path.clone(),
        pos,
        runtime.run_time_ticks,
    );
    Ok(())
}

/// Both endpoint families use the same lifecycle lock and selection rules.
/// No playback side effects are allowed before selecting a valid instance.
async fn handle_playback_report(
    state: &ApiState,
    auth: &AuthenticatedUser,
    kind: PlaybackReportKind,
    query: PlaybackReportQuery,
    body: Bytes,
    legacy_path: Option<(String, String)>,
    client: PlaybackClient,
) -> AppResult<StatusCode> {
    let occurred_at = Utc::now();
    let Some(body) = parse_playback_body(body) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let legacy = legacy_path.is_some();
    let (playback_user, mut report) = if let Some((user, id)) = legacy_path {
        let playback_user = playback_user_id(auth, Some(&user))?;
        let item_id = parse_session_media_id(state, &id).await?;
        (
            playback_user,
            legacy_user_playback_report(body, &query, item_id),
        )
    } else {
        let playback_user = playback_user_id(auth, query.user_id.as_deref())?;
        (playback_user, merge_playback_report(body, &query))
    };
    if legacy && kind == PlaybackReportKind::Progress && report.play_session_id.is_none() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'key')".into(),
        });
    }
    let item_id = report
        .item_id
        .as_deref()
        .and_then(resolve_playback_report_item_id);
    if item_id.is_none() && (report.item_id.is_some() || kind == PlaybackReportKind::Start) {
        return Ok(StatusCode::NO_CONTENT);
    }
    let kind = match (kind, report.played_to_completion) {
        (PlaybackReportKind::Progress, Some(true)) => PlaybackReportKind::Completion,
        _ => kind,
    };
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let Some(mut target) = state.playback_target(
        &auth.session_id,
        kind,
        item_id,
        report.play_session_id.as_deref(),
    ) else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let playback_user = bind_playback_user(
        &mut target,
        kind,
        playback_user,
        auth.is_admin && !legacy && query.user_id.is_none(),
    )?;
    tracing::debug!(
        ?kind,
        item_id = target.item_id,
        position_ticks = ?report.position_ticks,
        is_paused = ?effective_is_paused(&report),
        "playback report"
    );
    let starting = target.cached.is_none();
    let reauthorize = legacy
        || kind == PlaybackReportKind::Start
        || (kind == PlaybackReportKind::Stop && item_id.is_some());
    let mut runtime = resolve_runtime(state, playback_user, target, &report, reauthorize).await?;
    match kind {
        PlaybackReportKind::Start => {
            if !legacy {
                report.position_ticks.get_or_insert(0);
            }
            apply_playback_started(state, auth, runtime, &report, client, occurred_at).await?;
        }
        PlaybackReportKind::Progress | PlaybackReportKind::Completion => {
            persist_playback_progress(
                state,
                auth,
                &mut runtime,
                &report,
                occurred_at,
                legacy,
                starting,
            )
            .await?;
            let prev_audio = runtime.last_audio_stream_index;
            let prev_subtitle = runtime.last_subtitle_stream_index;
            if let Some(user_id) = runtime.playback_user() {
                maybe_remember_track_selections(state, user_id, &mut runtime, &report).await;
            }
            let track_changed = runtime.last_audio_stream_index != prev_audio
                || runtime.last_subtitle_stream_index != prev_subtitle;
            state.cache_playback_runtime(&auth.session_id, runtime.clone());
            emit_progress_runtime_and_events(
                state,
                auth,
                &mut runtime,
                &report,
                client,
                occurred_at,
                starting,
                track_changed,
            )
            .await?;
            state.cache_playback_runtime(&auth.session_id, runtime);
        }
        PlaybackReportKind::Stop => {
            apply_playback_stopped(state, auth, runtime, &report, occurred_at).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn playback_report(kind: PlaybackReportKind) -> MethodRouter<ApiState> {
    post(
        move |State(state): State<ApiState>,
              Extension(auth): Extension<AuthenticatedUser>,
              headers: HeaderMap,
              connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
              Query(query): Query<PlaybackReportQuery>,
              body: Bytes| async move {
            let client = PlaybackClient::from_request(&state, &headers, connect_info).await;
            handle_playback_report(&state, &auth, kind, query, body, None, client).await
        },
    )
}

pub(super) async fn ping_playback(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<PlaybackPingQuery>,
) -> AppResult<impl IntoResponse> {
    let play_session_id = required_play_session_id(&query)?;
    let occurred_at = Utc::now();
    state
        .inner
        .emit_playback_reporting(PlaybackReportingEvent::Ping {
            session_id: auth.session_id,
            play_session_id: play_session_id.to_string(),
            first_occurred_at: occurred_at,
            occurred_at,
        });
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_stopped(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Stop,
        query,
        body,
        None,
        PlaybackClient::default(),
    )
    .await
}

fn sync_snapshot_played_state(
    snapshot: &mut PlaybackRuntimeSnapshot,
    user_id: Uuid,
    target_ids: &[i64],
    played: bool,
) -> bool {
    if snapshot.playback_user() != Some(user_id) {
        return false;
    }
    if !target_ids.contains(&snapshot.item_id) && !target_ids.contains(&snapshot.resolved_item_id) {
        return false;
    }
    if played {
        snapshot.complete();
    } else {
        snapshot.completed = false;
        snapshot.last_position = None;
    }
    true
}

fn sync_cached_session_played_state(
    state: &ApiState,
    session_id: &str,
    user_id: Uuid,
    target_ids: &[i64],
    played: bool,
) {
    if let Some(PlaybackTarget {
        cached: Some(mut active),
        ..
    }) = state.playback_target(session_id, PlaybackReportKind::Progress, None, None)
        && sync_snapshot_played_state(&mut active, user_id, target_ids, played)
    {
        state.cache_playback_runtime(session_id, active);
    }
}

async fn set_item_played(
    state: ApiState,
    auth: AuthenticatedUser,
    user_id_str: String,
    id_str: String,
    played: bool,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_user_uuid(&user_id_str)?;
    let item_id = parse_session_media_id(&state, &id_str).await?;
    require_user_scope(&auth, user_id, "update")?;
    let item = require_item_access(&state, user_id, item_id).await?;
    let target_ids = if matches!(item.r#type.as_str(), "Series" | "Season") {
        let mut ids = emby_db::repo::items::get_item_tree_ids(&state.db, item_id).await?;
        if !ids.contains(&item_id) {
            ids.push(item_id);
        }
        ids
    } else {
        vec![item_id]
    };
    let now = chrono::Utc::now();
    {
        let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
        let _lifecycle_guard = lifecycle_lock.lock().await;
        if played {
            emby_db::repo::playstate::mark_played_many(&state.db, user_id, &target_ids, now)
                .await?;
        } else {
            emby_db::repo::playstate::mark_unplayed_many(&state.db, user_id, &target_ids).await?;
        }
        sync_cached_session_played_state(&state, &auth.session_id, user_id, &target_ids, played);
    }
    if let Ok(active_rows) = emby_db::repo::sessions::get_active(&state.db).await {
        for row in active_rows {
            if row.id != auth.session_id
                && (row.user_id == Some(user_id)
                    || row
                        .now_playing_item_id
                        .is_some_and(|np_id| target_ids.contains(&np_id)))
            {
                let lock = state.playback_lifecycle_lock(&row.id);
                let _guard = lock.lock().await;
                sync_cached_session_played_state(&state, &row.id, user_id, &target_ids, played);
            }
        }
    }
    state.invalidate_user_media_read_cache(user_id).await;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::ItemUserData {
            kind: if played {
                emby_core::webhook::ItemUserDataWebhookKind::MarkPlayed
            } else {
                emby_core::webhook::ItemUserDataWebhookKind::MarkUnplayed
            },
            user_id,
            item_id,
            library_id: Some(item.library_id),
            device_id: auth.device_id.clone(),
            is_favorite: None,
        });
    state
        .inner
        .emit_scrobble(emby_core::scrobble::ScrobbleEvent::PlaystateChanged {
            user_id,
            item_ids: target_ids,
            library_id: Some(item.library_id),
            played,
            occurred_at: now,
        });
    let data = build_user_item_data_json(&state, user_id, item_id).await?;
    Ok(Json(data))
}

pub(super) async fn mark_played(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    set_item_played(state, auth, user_id_str, id_str, true).await
}

pub(super) async fn mark_unplayed(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    set_item_played(state, auth, user_id_str, id_str, false).await
}

pub(super) fn legacy_playback_report(kind: PlaybackReportKind) -> MethodRouter<ApiState> {
    post(
        move |State(state): State<ApiState>,
              Extension(auth): Extension<AuthenticatedUser>,
              headers: HeaderMap,
              connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
              Path(path): Path<(String, String)>,
              Query(query): Query<PlaybackReportQuery>,
              body: Bytes| async move {
            let client = PlaybackClient::from_request(&state, &headers, connect_info).await;
            handle_playback_report(&state, &auth, kind, query, body, Some(path), client).await
        },
    )
}

pub(super) async fn report_user_stopped(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(path): Path<(String, String)>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Stop,
        query,
        body,
        Some(path),
        PlaybackClient::default(),
    )
    .await
}

pub(super) async fn update_user_data(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, item_id_str)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let user_id = parse_user_uuid(&user_id_str)?;
    let item_id = parse_session_media_id(&state, &item_id_str).await?;
    require_user_scope(&auth, user_id, "update")?;
    let item = require_item_access(&state, user_id, item_id).await?;
    let explicit_played = body.get("Played").and_then(|value| value.as_bool());
    let previous_played =
        if explicit_played.is_some() && state.inner.has_active_scrobble_user(user_id) {
            emby_db::repo::playstate::get(&state.db, user_id, item_id)
                .await?
                .map(|row| row.played)
                .unwrap_or(false)
        } else {
            false
        };
    let playback_position = body
        .get("PlaybackPositionTicks")
        .and_then(|value| value.as_i64())
        .unwrap_or(0)
        .max(0);
    let played = explicit_played.unwrap_or(false);
    let play_count = body
        .get("PlayCount")
        .and_then(|value| value.as_i64())
        .and_then(|value| i32::try_from(value).ok())
        .map(|count| count.max(0));
    emby_db::repo::playstate::update_from_user_data(
        &state.db,
        user_id,
        item_id,
        playback_position,
        played,
        play_count,
    )
    .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    if let Some(new_played) = explicit_played
        && new_played != previous_played
    {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::PlaystateChanged {
                user_id,
                item_ids: vec![item_id],
                library_id: Some(item.library_id),
                played: new_played,
                occurred_at: chrono::Utc::now(),
            });
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn build_user_item_data_json(
    state: &ApiState,
    user_id: Uuid,
    item_id: i64,
) -> AppResult<Value> {
    let Some(row) = emby_db::repo::playstate::get(&state.db, user_id, item_id).await? else {
        return Ok(crate::routes::items::default_user_data_json());
    };
    let runtime_ticks = emby_db::repo::items::get_by_id(&state.db, item_id)
        .await?
        .and_then(|item| item.run_time_ticks);
    Ok(crate::routes::items::user_data_json(&row, runtime_ticks))
}

fn trigger_clouddrive_prefetch_start(
    state: &ApiState,
    session_id: &str,
    play_session_id: Option<String>,
    item_path: Option<String>,
) {
    let Some(path) = item_path.filter(|p| !p.trim().is_empty()) else {
        return;
    };
    state
        .clouddrive
        .spawn_playback_start(session_id.to_string(), play_session_id, path);
}

fn trigger_clouddrive_prefetch_progress(
    state: &ApiState,
    session_id: &str,
    play_session_id: Option<String>,
    item_path: Option<String>,
    position_ticks: i64,
    run_time_ticks: Option<i64>,
) {
    let Some(path) = item_path.filter(|p| !p.trim().is_empty()) else {
        return;
    };
    state.clouddrive.spawn_playback_progress(
        session_id.to_string(),
        play_session_id,
        path,
        position_ticks,
        run_time_ticks,
    );
}

fn trigger_clouddrive_prefetch_stopped(
    state: &ApiState,
    session_id: &str,
    play_session_id: Option<String>,
    item_path: Option<String>,
) {
    // A pathless stop clears all markers for the session, including unrelated local files.
    if item_path.is_some() {
        state
            .clouddrive
            .spawn_playback_stopped(session_id.to_string(), play_session_id, item_path);
    }
}

struct ItemTrackContext {
    item_id: i64,
    series_id: Option<i64>,
    media_path: Option<String>,
    streams: Vec<emby_dto::media_source::MediaStream>,
}

async fn load_effective_track_preferences(
    state: &ApiState,
    user_id: Uuid,
) -> Option<emby_app::track_selection::EffectiveTrackPreferences> {
    let user = match emby_db::repo::users::get_by_id(&state.db, user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%user_id, %error, "Failed to read user track memory preferences");
            return None;
        }
    };
    let global_prefs = state
        .runtime_config
        .read()
        .await
        .playback_track_preferences
        .clone();
    Some(
        emby_app::track_selection::EffectiveTrackPreferences::resolve(
            &global_prefs,
            &user.configuration,
        ),
    )
}

fn item_media_streams(
    row: &emby_db::models::MediaItemRow,
) -> Vec<emby_dto::media_source::MediaStream> {
    let stored_streams: Vec<emby_dto::media_source::MediaStream> =
        serde_json::from_value(row.media_streams.clone()).unwrap_or_default();
    if !stored_streams.is_empty() {
        return crate::routes::items::normalize_media_streams(stored_streams);
    }
    let stored_sources: Vec<emby_dto::media_source::MediaSourceInfo> =
        serde_json::from_value(row.media_sources.clone()).unwrap_or_default();
    stored_sources
        .into_iter()
        .find(|source| !source.media_streams.is_empty())
        .map(|source| crate::routes::items::normalize_media_streams(source.media_streams))
        .unwrap_or_default()
}

async fn load_item_track_context(
    state: &ApiState,
    user_id: Uuid,
    runtime: &PlaybackRuntimeSnapshot,
) -> Option<ItemTrackContext> {
    let item = match emby_db::repo::items::get_by_id(&state.db, runtime.resolved_item_id).await {
        Ok(item) => item,
        Err(error) => {
            tracing::warn!(
                %user_id,
                item_id = runtime.resolved_item_id,
                %error,
                "Failed to load media item while remembering track selection"
            );
            return None;
        }
    };
    let series_id = item
        .as_ref()
        .and_then(|row| row.series_id)
        .or(runtime.series_id);
    let media_path = item
        .as_ref()
        .and_then(|row| row.play_path().map(str::to_owned));
    let streams = item.as_ref().map(item_media_streams).unwrap_or_default();
    Some(ItemTrackContext {
        item_id: runtime.item_id,
        series_id,
        media_path,
        streams,
    })
}

async fn compute_default_selected_tracks(
    state: &ApiState,
    user_id: Uuid,
    ctx: &ItemTrackContext,
    effective_prefs: &emby_app::track_selection::EffectiveTrackPreferences,
) -> emby_app::track_selection::SelectedTracks {
    let remembered_rows = emby_db::repo::track_selections::get_for_playback(
        &state.db,
        user_id,
        ctx.item_id,
        ctx.series_id,
    )
    .await
    .unwrap_or_default();
    let remembered = emby_app::track_selection::RememberedTracks::from_rows(&remembered_rows);
    emby_app::track_selection::select_default_tracks(
        &ctx.streams,
        ctx.media_path.as_deref(),
        effective_prefs,
        &remembered,
        None,
        None,
    )
}

async fn persist_reported_track_fingerprint(
    state: &ApiState,
    user_id: Uuid,
    item_id: i64,
    series_id: Option<i64>,
    track_type: &str,
    fingerprint: &emby_app::track_selection::TrackFingerprint,
) {
    let selection = match serde_json::to_value(fingerprint) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                %user_id,
                item_id,
                track_type,
                %error,
                "Failed to serialize reported track fingerprint"
            );
            return;
        }
    };
    if let Err(error) = emby_db::repo::track_selections::upsert_for_item_and_series(
        &state.db, user_id, item_id, series_id, track_type, &selection,
    )
    .await
    {
        tracing::warn!(
            %user_id,
            item_id,
            ?series_id,
            track_type,
            %error,
            "Failed to persist reported track selection"
        );
    }
}

fn audio_fingerprint_for_streams(
    streams: &[emby_dto::media_source::MediaStream],
    media_path: Option<&str>,
    audio_index: i32,
) -> Option<emby_app::track_selection::TrackFingerprint> {
    streams
        .iter()
        .find(|stream| {
            stream.index == audio_index
                && stream.stream_type == Some(emby_dto::enums::MediaStreamType::Audio)
        })
        .map(|stream| emby_app::track_selection::TrackFingerprint::from_stream(stream, media_path))
}

fn subtitle_fingerprint_for_streams(
    streams: &[emby_dto::media_source::MediaStream],
    media_path: Option<&str>,
    subtitle_index: i32,
) -> Option<emby_app::track_selection::TrackFingerprint> {
    if subtitle_index < 0 {
        return Some(emby_app::track_selection::TrackFingerprint::disabled());
    }
    streams
        .iter()
        .find(|stream| {
            stream.index == subtitle_index
                && stream.stream_type == Some(emby_dto::enums::MediaStreamType::Subtitle)
        })
        .map(|stream| emby_app::track_selection::TrackFingerprint::from_stream(stream, media_path))
}

async fn persist_reported_tracks(
    state: &ApiState,
    user_id: Uuid,
    ctx: &ItemTrackContext,
    audio_index: Option<i32>,
    subtitle_index: Option<i32>,
) {
    if let Some(fp) = audio_index
        .and_then(|idx| audio_fingerprint_for_streams(&ctx.streams, ctx.media_path.as_deref(), idx))
    {
        persist_reported_track_fingerprint(
            state,
            user_id,
            ctx.item_id,
            ctx.series_id,
            "audio",
            &fp,
        )
        .await;
    }
    if let Some(fp) = subtitle_index.and_then(|idx| {
        subtitle_fingerprint_for_streams(&ctx.streams, ctx.media_path.as_deref(), idx)
    }) {
        persist_reported_track_fingerprint(
            state,
            user_id,
            ctx.item_id,
            ctx.series_id,
            "subtitle",
            &fp,
        )
        .await;
    }
}

async fn maybe_remember_track_selections(
    state: &ApiState,
    user_id: Uuid,
    runtime: &mut PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
) {
    let audio_changed = report.audio_stream_index.is_some()
        && report.audio_stream_index != runtime.last_audio_stream_index;
    let subtitle_changed = report.subtitle_stream_index.is_some()
        && report.subtitle_stream_index != runtime.last_subtitle_stream_index;
    if !audio_changed && !subtitle_changed {
        return;
    }
    let audio_initial = runtime.last_audio_stream_index.is_none();
    let subtitle_initial = runtime.last_subtitle_stream_index.is_none();
    if audio_changed {
        runtime.last_audio_stream_index = report.audio_stream_index;
    }
    if subtitle_changed {
        runtime.last_subtitle_stream_index = report.subtitle_stream_index;
    }
    let Some(effective_prefs) = load_effective_track_preferences(state, user_id).await else {
        return;
    };
    let mut audio_index = audio_changed
        .then_some(report.audio_stream_index)
        .flatten()
        .filter(|_| effective_prefs.remember_audio_selections);
    let mut subtitle_index = subtitle_changed
        .then_some(report.subtitle_stream_index)
        .flatten()
        .filter(|_| effective_prefs.remember_subtitle_selections);
    if audio_index.is_none() && subtitle_index.is_none() {
        return;
    }
    let Some(ctx) = load_item_track_context(state, user_id, runtime).await else {
        return;
    };
    let check_audio_initial = audio_index.is_some() && audio_initial;
    let check_subtitle_initial = subtitle_index.is_some() && subtitle_initial;
    if check_audio_initial || check_subtitle_initial {
        let default_selected =
            compute_default_selected_tracks(state, user_id, &ctx, &effective_prefs).await;
        if check_audio_initial && audio_index == default_selected.audio_index {
            audio_index = None;
        }
        if check_subtitle_initial
            && subtitle_index.filter(|&index| index >= 0) == default_selected.subtitle_index
        {
            subtitle_index = None;
        }
    }
    persist_reported_tracks(state, user_id, &ctx, audio_index, subtitle_index).await;
}

#[cfg(test)]
mod playstate_unit_tests {
    use super::*;
    use emby_core::playback_reporting::PlaybackReportingQueue;

    #[test]
    fn unchanged_heartbeats_emit_none_deltas_enabling_o1_queue_coalescing() {
        let mut last_paused = Some(false);
        let mut last_method = Some("DirectPlay".to_string());

        // Repeated unpaused DirectPlay heartbeats produce `(None, None)` -> plain heartbeats.
        assert_eq!(
            compute_heartbeat_deltas(
                &mut last_paused,
                &mut last_method,
                Some(false),
                Some("DirectPlay".into()),
            ),
            (None, None)
        );

        let queue = PlaybackReportingQueue::with_capacity(8);
        let uid = Uuid::new_v4();
        let base = Utc::now();
        for step in 0..5 {
            let (is_paused, play_method) = compute_heartbeat_deltas(
                &mut last_paused,
                &mut last_method,
                Some(false),
                Some("DirectPlay".into()),
            );
            let at = base + chrono::Duration::seconds(step * 10);
            assert!(queue.enqueue(PlaybackReportingEvent::Progress {
                session_id: "sess-1".into(),
                user_id: uid,
                logical_item_id: Some(42),
                item_id: Some(42),
                play_session_id: Some("ps-1".into()),
                play_method,
                is_paused,
                client_name: None,
                device_id: "dev-1".into(),
                device_name: None,
                remote_address: None,
                first_occurred_at: at,
                occurred_at: at,
            }));
        }
        let (batch, _) = queue.pop_batch(16);
        assert_eq!(
            batch.len(),
            1,
            "5 unchanged heartbeats must coalesce into 1"
        );

        // Pause transition and play-method switch emit explicit deltas.
        assert_eq!(
            compute_heartbeat_deltas(
                &mut last_paused,
                &mut last_method,
                Some(true),
                Some("Transcode".into()),
            ),
            (Some(true), Some("Transcode".into()))
        );
        assert_eq!(
            compute_heartbeat_deltas(
                &mut last_paused,
                &mut last_method,
                Some(true),
                Some("Transcode".into()),
            ),
            (None, None)
        );
    }

    #[test]
    fn sync_snapshot_played_state_updates_matching_active_runtime() {
        let uid = Uuid::new_v4();
        let mut snap = PlaybackRuntimeSnapshot {
            user_id: uid,
            item_id: 100,
            resolved_item_id: 101,
            last_position: Some((500_000_000, Utc::now())),
            completed: false,
            ..Default::default()
        };

        assert!(!sync_snapshot_played_state(
            &mut snap,
            Uuid::new_v4(),
            &[100],
            true
        ));
        assert!(!sync_snapshot_played_state(&mut snap, uid, &[999], true));
        assert!(!snap.completed);

        assert!(sync_snapshot_played_state(&mut snap, uid, &[101], true));
        assert!(snap.completed);
        assert!(snap.last_position.is_none());

        assert!(sync_snapshot_played_state(&mut snap, uid, &[100], false));
        assert!(!snap.completed);
        assert!(snap.last_position.is_none());
    }

    #[test]
    fn scrobble_progress_decision_detects_seeks_and_15m_keepalive_without_spam() {
        let t0 = Utc::now();
        let mut last = Some((0_i64, t0, false));

        // Steady 10s heartbeats within 30s tolerance -> no scrobble spam.
        assert!(!update_scrobble_progress_decision(
            &mut last,
            Some(10 * 10_000_000),
            false,
            t0 + chrono::Duration::seconds(10),
            false,
        ));
        assert_eq!(last, Some((0, t0, false)));

        // Forward seek > 30s (at t=+20s, jumped to 5m=300s) -> immediate scrobble!
        let t_seek = t0 + chrono::Duration::seconds(20);
        assert!(update_scrobble_progress_decision(
            &mut last,
            Some(300 * 10_000_000),
            false,
            t_seek,
            false,
        ));
        assert_eq!(last, Some((300 * 10_000_000, t_seek, false)));

        // Paused heartbeat never emits Progress.
        assert!(!update_scrobble_progress_decision(
            &mut last,
            Some(900 * 10_000_000),
            true,
            t_seek + chrono::Duration::seconds(10),
            false,
        ));

        // 15-minute steady playback keepalive -> emits once and resets baseline.
        let t_keepalive = t_seek + chrono::Duration::minutes(15);
        assert!(update_scrobble_progress_decision(
            &mut last,
            Some((300 + 15 * 60) * 10_000_000),
            false,
            t_keepalive,
            false,
        ));
        assert_eq!(
            last,
            Some(((300 + 15 * 60) * 10_000_000, t_keepalive, false))
        );
    }
}
