use super::*;
use crate::state::{PlaybackReportKind, PlaybackRuntimeSnapshot, PlaybackTarget};
use chrono::{DateTime, Utc};
use emby_core::playback_reporting::PlaybackReportingEvent;

fn extract_request_ip(
    headers: &axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Option<String> {
    crate::middleware::auth::request_ip_address(headers)
        .or_else(|| connect_info.map(|Extension(ConnectInfo(addr))| addr.ip().to_string()))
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
    let requested = requested_user_id
        .map(|value| {
            Uuid::parse_str(value).map_err(|_| AppError::ValidationError("Invalid user ID".into()))
        })
        .transpose()?;
    if let Some(user_id) = requested {
        if !auth.is_admin && auth.user_id != user_id {
            return Err(AppError::Forbidden(
                "Cannot update another user's data".into(),
            ));
        }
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
    fn from_request(
        headers: &HeaderMap,
        connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ) -> Self {
        Self {
            remote_ip: extract_request_ip(headers, connect_info),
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
        runtime.run_time_ticks = item.as_ref().and_then(|row| row.run_time_ticks);
        runtime.library_id = item.as_ref().map(|row| row.library_id);
        runtime.item_path = item.and_then(|row| row.path);
        runtime.media_source_id = source.map(str::to_owned);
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
    runtime.accept_position(position_ticks, occurred_at);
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
        state
            .inner
            .emit_playback_reporting(PlaybackReportingEvent::Start {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id: item_id,
                item_id: resolved_item_id,
                play_session_id: report.play_session_id.clone(),
                play_method,
                is_paused: effective_is_paused(report),
                client_name: auth.client_name.clone(),
                device_id: auth.device_id.clone(),
                device_name: client.device_name,
                remote_address: client.remote_ip,
                occurred_at,
            });
    }
    Ok(())
}

async fn emit_progress_runtime_and_events(
    state: &ApiState,
    auth: &AuthenticatedUser,
    runtime: &PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    client: PlaybackClient,
    occurred_at: DateTime<Utc>,
) -> AppResult<()> {
    let playback_user = runtime.playback_user();
    let item_id = runtime.resolved_item_id;
    let pause_transition =
        update_playback_runtime_state(state, &auth.session_id, report, false).await?;
    // Always emit a PlaybackReporting progress heartbeat (independent of
    // pause transitions or scrobble state) so continuous uninterrupted playback
    // stays fresh past the 2-minute staleness threshold.
    if let Some(user_id) = playback_user {
        let play_method = resolve_reporting_play_method(
            state,
            report.play_method.as_ref(),
            report.play_session_id.as_deref(),
            &auth.device_id,
            Some(item_id),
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
                play_method,
                is_paused: effective_is_paused(report),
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
    }
    state.invalidate_active_sessions_snapshot();
    Ok(())
}

async fn apply_playback_stopped(
    state: &ApiState,
    auth: &AuthenticatedUser,
    runtime: PlaybackRuntimeSnapshot,
    report: &PlaybackProgressInfo,
    occurred_at: DateTime<Utc>,
) -> AppResult<()> {
    let playback_user = runtime.playback_user();
    let item_id = runtime.item_id;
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
            state.cache_playback_runtime(&auth.session_id, runtime.clone());
            emit_progress_runtime_and_events(state, auth, &runtime, &report, client, occurred_at)
                .await?;
        }
        PlaybackReportKind::Stop => {
            apply_playback_stopped(state, auth, runtime, &report, occurred_at).await?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_started(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Start,
        query,
        body,
        None,
        PlaybackClient::from_request(&headers, connect_info),
    )
    .await
}

pub(super) async fn report_playback_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Progress,
        query,
        body,
        None,
        PlaybackClient::from_request(&headers, connect_info),
    )
    .await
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

async fn set_item_played(
    state: ApiState,
    auth: AuthenticatedUser,
    user_id_str: String,
    id_str: String,
    played: bool,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let item_id = parse_session_media_id(&state, &id_str).await?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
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
    if played {
        emby_db::repo::playstate::mark_played_many(&state.db, user_id, &target_ids, now).await?;
    } else {
        emby_db::repo::playstate::mark_unplayed_many(&state.db, user_id, &target_ids).await?;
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

pub(super) async fn report_user_playing(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(path): Path<(String, String)>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Start,
        query,
        body,
        Some(path),
        PlaybackClient::from_request(&headers, connect_info),
    )
    .await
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

pub(super) async fn report_user_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(path): Path<(String, String)>,
    Query(query): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<StatusCode> {
    handle_playback_report(
        &state,
        &auth,
        PlaybackReportKind::Progress,
        query,
        body,
        Some(path),
        PlaybackClient::from_request(&headers, connect_info),
    )
    .await
}

pub(super) async fn update_user_data(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, item_id_str)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    let item_id = parse_session_media_id(&state, &item_id_str).await?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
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
    state
        .clouddrive
        .spawn_playback_stopped(session_id.to_string(), play_session_id, item_path);
}
