use super::*;

fn extract_request_ip(
    headers: &axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Option<String> {
    if let Some(xff) = headers
        .get("X-Forwarded-For")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(xff.to_string());
    }
    if let Some(real_ip) = headers
        .get("X-Real-IP")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(real_ip.to_string());
    }
    connect_info.map(|Extension(ConnectInfo(addr))| addr.ip().to_string())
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
    item_id: Option<Uuid>,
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
    item_id: Uuid,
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
    // version of this entity in the same library (both `mediasource_<public_id>`
    // / `media_sources[*].Id` and legacy version UUID/public_id forms). Fall
    // back to the authorized item rather than rejecting playback reports from
    // clients that send opaque or stale MediaSourceId values.
    if let Some(source_item) =
        emby_db::repo::items::get_by_entity_media_source_id(&state.db, item.entity_id, ms_id)
            .await?
        && source_item.library_id == item.library_id
    {
        return Ok(Some(source_item));
    }
    let alt_version = if let Ok(uuid) = Uuid::parse_str(ms_id) {
        emby_db::repo::items::get_by_id(&state.db, uuid).await?
    } else if let Ok(public_id) = ms_id.parse::<i64>() {
        emby_db::repo::items::get_by_public_id(&state.db, public_id).await?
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

pub(super) async fn report_playback_started(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let body = merge_playback_report(parse_playback_body(body)?, &q);
    let playback_user = playback_user_id(&auth, q.user_id.as_deref())?;
    let remote_ip = extract_request_ip(&headers, connect_info);
    let device_name = extract_request_device_name(&headers);
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    tracing::info!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        is_paused = body.is_paused.unwrap_or(false),
        "playback started report"
    );
    if let Some(item_id_str) = &body.item_id
        && let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await?
    {
        let item = resolve_playback_media_item(
            &state,
            playback_user,
            item_id,
            body.media_source_id.as_deref(),
        )
        .await?;
        let pos = body.position_ticks.unwrap_or(0);
        emby_db::repo::sessions::update_now_playing(
            &state.db,
            &auth.session_id,
            Some(item_id),
            Some(pos),
        )
        .await?;
        if let Some(user_id) = playback_user {
            emby_db::repo::playstate::record_playback_started(
                &state.db,
                user_id,
                item_id,
                occurred_at,
            )
            .await?;
            state.invalidate_user_media_read_cache(user_id).await;
            activity::record_playback_event(&state, &auth, user_id, item_id, true).await?;
        }
        let resolved_item_id = item.as_ref().map(|item| item.id).unwrap_or(item_id);
        let item_runtime = item.as_ref().and_then(|item| item.run_time_ticks);
        let item_library_id = item.as_ref().map(|item| item.library_id);
        let item_path = item.and_then(|item| item.path);
        let play_method = resolve_reporting_play_method(
            &state,
            body.play_method.as_ref(),
            body.play_session_id.as_deref(),
            &auth.device_id,
            Some(resolved_item_id),
        );
        state.cache_playback_runtime(
            &auth.session_id,
            item_id,
            resolved_item_id,
            item_library_id,
            body.media_source_id.clone(),
            body.play_session_id.clone(),
            item_runtime,
            item_path.clone(),
        );
        trigger_clouddrive_prefetch_start(
            &state,
            &auth.session_id,
            body.play_session_id.clone(),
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
                position_ticks: Some(pos),
                played_to_completion: false,
                play_session_id: body.play_session_id.clone(),
                media_source_id: body.media_source_id.clone(),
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
                    play_session_id: body.play_session_id.clone(),
                    position_ticks: Some(pos),
                    run_time_ticks: item_runtime,
                    played_to_completion: false,
                });
            state.inner.emit_playback_reporting(
                emby_core::playback_reporting::PlaybackReportingEvent::Start {
                    session_id: auth.session_id.clone(),
                    user_id,
                    logical_item_id: item_id,
                    item_id: resolved_item_id,
                    play_session_id: body.play_session_id.clone(),
                    play_method,
                    is_paused: effective_is_paused(&body).unwrap_or(false),
                    client_name: auth.client_name.clone(),
                    device_id: auth.device_id.clone(),
                    device_name,
                    remote_address: remote_ip,
                    occurred_at,
                },
            );
        }
    }
    let _ = update_playback_runtime_state(&state, &auth.session_id, &body, true).await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let body = merge_playback_report(parse_playback_body(body)?, &q);
    let playback_user = playback_user_id(&auth, q.user_id.as_deref())?;
    let remote_ip = extract_request_ip(&headers, connect_info);
    let device_name = extract_request_device_name(&headers);
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    tracing::debug!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        is_paused = body.is_paused.unwrap_or(false),
        event = ?body.event_name,
        "playback progress report"
    );
    let mut logical_item_id: Option<Uuid> = None;
    let mut resolved_item_id: Option<Uuid> = None;
    let mut resolved_library_id: Option<Uuid> = None;
    let mut resolved_runtime_ticks: Option<i64> = None;
    let mut resolved_item_path: Option<String> = None;
    if let Some(item_id_str) = &body.item_id
        && let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await?
    {
        logical_item_id = Some(item_id);
        // Playback start already authorizes the item and caches its runtime
        // (including `Some(None)` for unprobed remote STRM items). If a
        // client skips `/Sessions/Playing` and goes straight to `/Progress`,
        // authorize once on cache miss, cache the runtime, and mark the
        // session's now-playing item so batched progress persists reliably.
        let pos = body.position_ticks.unwrap_or(0);
        match state.cached_playback_runtime(
            &auth.session_id,
            item_id,
            body.media_source_id.as_deref(),
        ) {
            Some(cached) => {
                state.bind_playback_runtime_play_session_id(
                    &auth.session_id,
                    item_id,
                    body.play_session_id.as_deref(),
                );
                resolved_item_id = Some(cached.resolved_item_id);
                resolved_library_id = cached.library_id;
                resolved_runtime_ticks = cached.run_time_ticks;
                resolved_item_path = cached.item_path;
            }
            None => {
                let item = resolve_playback_media_item(
                    &state,
                    playback_user,
                    item_id,
                    body.media_source_id.as_deref(),
                )
                .await?;
                let version_id = item.as_ref().map(|item| item.id).unwrap_or(item_id);
                resolved_item_id = Some(version_id);
                resolved_library_id = item.as_ref().map(|item| item.library_id);
                let runtime = item.as_ref().and_then(|item| item.run_time_ticks);
                resolved_runtime_ticks = runtime;
                let path = item.and_then(|item| item.path);
                resolved_item_path = path.clone();
                state.cache_playback_runtime(
                    &auth.session_id,
                    item_id,
                    version_id,
                    resolved_library_id,
                    body.media_source_id.clone(),
                    body.play_session_id.clone(),
                    runtime,
                    path,
                );
                emby_db::repo::sessions::update_now_playing(
                    &state.db,
                    &auth.session_id,
                    Some(item_id),
                    Some(pos),
                )
                .await?;
            }
        }
    } else if let Some(cached) = state.cached_session_playback_runtime(&auth.session_id) {
        logical_item_id = Some(cached.item_id);
        resolved_item_id = Some(cached.resolved_item_id);
        resolved_library_id = cached.library_id;
        resolved_runtime_ticks = cached.run_time_ticks;
        resolved_item_path = cached.item_path;
    }
    if let Some(item_id) = logical_item_id {
        let pos = body.position_ticks.unwrap_or(0);
        trigger_clouddrive_prefetch_progress(
            &state,
            &auth.session_id,
            body.play_session_id.clone(),
            resolved_item_path,
            pos,
            resolved_runtime_ticks,
        );
        if body.played_to_completion == Some(true)
            && let Some(user_id) = playback_user
        {
            // Completion marks an episode/movie as watched and must never
            // be dropped when the lossy progress heartbeat channel is full.
            emby_db::repo::playstate::record_playback_progress(
                &state.db,
                user_id,
                item_id,
                pos,
                resolved_runtime_ticks,
                Some(true),
                occurred_at,
            )
            .await?;
            state.invalidate_user_media_read_cache(user_id).await;
            if state.mark_playback_scrobble_completed(&auth.session_id, item_id) {
                state
                    .inner
                    .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                        kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                        user_id,
                        item_id: resolved_item_id.unwrap_or(item_id),
                        library_id: resolved_library_id,
                        session_id: auth.session_id.clone(),
                        play_session_id: body.play_session_id.clone(),
                        position_ticks: Some(pos),
                        run_time_ticks: resolved_runtime_ticks,
                        played_to_completion: true,
                    });
            }
        } else if pos > 0
            && let Err(error) = state.playback_progress_tx.try_send(PlaybackProgressUpdate {
                session_id: auth.session_id.clone(),
                user_id: playback_user.unwrap_or(Uuid::nil()),
                item_id,
                position_ticks: pos,
                run_time_ticks: resolved_runtime_ticks,
                played_to_completion: body.played_to_completion,
                reported_at: occurred_at,
            })
        {
            match error {
                tokio::sync::mpsc::error::TrySendError::Full(_) => {
                    tracing::debug!(session_id = %auth.session_id, "playback progress queue full; coalescing heartbeat");
                }
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    tracing::warn!(session_id = %auth.session_id, "playback progress worker channel closed");
                }
            }
        }
    }
    let pause_transition =
        update_playback_runtime_state(&state, &auth.session_id, &body, false).await?;
    // Always emit a PlaybackReporting progress heartbeat (independent of
    // pause transitions or scrobble state) so continuous uninterrupted playback
    // stays fresh past the 2-minute staleness threshold.
    if let Some(user_id) = playback_user {
        let play_method = resolve_reporting_play_method(
            &state,
            body.play_method.as_ref(),
            body.play_session_id.as_deref(),
            &auth.device_id,
            resolved_item_id,
        );
        state.inner.emit_playback_reporting(
            emby_core::playback_reporting::PlaybackReportingEvent::Progress {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id,
                item_id: resolved_item_id,
                play_session_id: body.play_session_id.clone(),
                play_method,
                is_paused: effective_is_paused(&body),
                client_name: auth.client_name.clone(),
                device_id: auth.device_id.clone(),
                device_name,
                remote_address: remote_ip,
                occurred_at,
            },
        );
    }
    if let (Some(transition), Some(item_id)) = (pause_transition, resolved_item_id) {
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
                library_id: resolved_library_id,
                session_id: auth.session_id.clone(),
                device_id: auth.device_id.clone(),
                position_ticks: body.position_ticks,
                played_to_completion: body.played_to_completion.unwrap_or(false),
                play_session_id: body.play_session_id.clone(),
                media_source_id: body.media_source_id.clone(),
            });
        if let Some(user_id) = playback_user
            && body.played_to_completion != Some(true)
            && !state.is_playback_scrobble_completed(&auth.session_id, item_id)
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
                    library_id: resolved_library_id,
                    session_id: auth.session_id.clone(),
                    play_session_id: body.play_session_id.clone(),
                    position_ticks: body.position_ticks,
                    run_time_ticks: resolved_runtime_ticks,
                    played_to_completion: body.played_to_completion.unwrap_or(false),
                });
        }
    }
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn ping_playback(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<PlaybackPingQuery>,
) -> AppResult<impl IntoResponse> {
    // Emby accepts this as a query-only heartbeat. In particular, it must not
    // require a JSON body because several playback clients send no body here.
    let play_session_id = required_play_session_id(&query)?;
    state.inner.emit_playback_reporting(
        emby_core::playback_reporting::PlaybackReportingEvent::Ping {
            session_id: auth.session_id,
            play_session_id: play_session_id.to_string(),
            occurred_at: chrono::Utc::now(),
        },
    );
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_stopped(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let body = merge_playback_report(parse_playback_body(body)?, &q);
    if let Some(play_session_id) = body
        .play_session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        state
            .transcode_manager
            .stop_for_device(play_session_id, &auth.device_id)
            .await;
    }
    let playback_user = playback_user_id(&auth, q.user_id.as_deref())?;
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    tracing::info!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        "playback stopped report"
    );
    let mut stopped_item_path: Option<String> = None;
    let mut stopped_logical_item_id: Option<Uuid> = None;
    let mut stopped_webhook_ctx: Option<(Uuid, Option<Uuid>, Option<i64>, bool)> = None;
    let mut clear_session_now_playing = false;
    if let Some(item_id_str) = &body.item_id {
        if let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await? {
            stopped_logical_item_id = Some(item_id);
            let (matched_active, cached_stopped) = state.clear_playback_runtime_if_matches(
                &auth.session_id,
                Some(item_id),
                body.play_session_id.as_deref(),
            );
            clear_session_now_playing = matched_active;
            let item = resolve_playback_media_item(
                &state,
                playback_user,
                item_id,
                body.media_source_id.as_deref(),
            )
            .await?;
            // Prefer the exact version path recorded at Start when Stop omits MediaSourceId.
            let omit_ms = body
                .media_source_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty());
            let matching_cached = cached_stopped.filter(|snap| snap.item_id == item_id);
            stopped_item_path = if omit_ms {
                matching_cached
                    .as_ref()
                    .and_then(|snap| snap.item_path.clone())
                    .or_else(|| item.as_ref().and_then(|item| item.path.clone()))
            } else {
                item.as_ref().and_then(|item| item.path.clone())
            };
            let resolved_item_id = if omit_ms {
                matching_cached
                    .as_ref()
                    .map(|snap| snap.resolved_item_id)
                    .or_else(|| item.as_ref().map(|item| item.id))
                    .unwrap_or(item_id)
            } else {
                item.as_ref().map(|item| item.id).unwrap_or(item_id)
            };
            let run_time_ticks = if omit_ms {
                matching_cached
                    .as_ref()
                    .and_then(|snap| snap.run_time_ticks)
                    .or_else(|| item.as_ref().and_then(|item| item.run_time_ticks))
            } else {
                item.as_ref().and_then(|item| item.run_time_ticks)
            };
            let library_id = matching_cached
                .as_ref()
                .and_then(|snap| snap.library_id)
                .or_else(|| item.as_ref().map(|item| item.library_id));
            let scrobble_already_completed = matching_cached
                .as_ref()
                .is_some_and(|snap| snap.scrobble_completion_sent);
            stopped_webhook_ctx = Some((
                resolved_item_id,
                library_id,
                run_time_ticks,
                scrobble_already_completed,
            ));
        }
    } else {
        let (matched_active, cached_stopped) = state.clear_playback_runtime_if_matches(
            &auth.session_id,
            None,
            body.play_session_id.as_deref(),
        );
        clear_session_now_playing = matched_active;
        if let Some(cached) = cached_stopped {
            stopped_logical_item_id = Some(cached.item_id);
            stopped_item_path = cached.item_path;
            stopped_webhook_ctx = Some((
                cached.resolved_item_id,
                cached.library_id,
                cached.run_time_ticks,
                cached.scrobble_completion_sent,
            ));
        }
    }
    if let (Some(user_id), Some(logical_item_id)) = (playback_user, stopped_logical_item_id) {
        let pos = body.position_ticks.unwrap_or(0);
        let run_time_ticks = stopped_webhook_ctx.and_then(|(_, _, rt, _)| rt);
        emby_db::repo::playstate::record_playback_progress(
            &state.db,
            user_id,
            logical_item_id,
            pos,
            run_time_ticks,
            body.played_to_completion,
            occurred_at,
        )
        .await?;
        state.invalidate_user_media_read_cache(user_id).await;
        activity::record_playback_event(&state, &auth, user_id, logical_item_id, false).await?;
    }
    trigger_clouddrive_prefetch_stopped(
        &state,
        &auth.session_id,
        body.play_session_id.clone(),
        stopped_item_path,
    );
    if clear_session_now_playing
        && emby_db::repo::sessions::clear_now_playing_if_matches(
            &state.db,
            &auth.session_id,
            stopped_logical_item_id,
        )
        .await?
    {
        update_session_runtime_state(&state, &auth.session_id, |session_state| {
            session_state.remove(PLAY_QUEUE_STATE_KEY);
            session_state.remove(PLAYER_STATE_KEY);
            session_state.remove(CURRENT_PLAYLIST_ITEM_ID_KEY);
        })
        .await?;
    }
    if let Some(user_id) = playback_user {
        state.inner.emit_playback_reporting(
            emby_core::playback_reporting::PlaybackReportingEvent::Stop {
                session_id: auth.session_id.clone(),
                user_id,
                logical_item_id: stopped_logical_item_id,
                item_id: stopped_webhook_ctx.map(|(id, _, _, _)| id),
                play_session_id: body.play_session_id.clone(),
                occurred_at,
            },
        );
    }
    if let Some((item_id, library_id, run_time_ticks, scrobble_already_completed)) =
        stopped_webhook_ctx
    {
        let pos = body.position_ticks.unwrap_or(0);
        let played_to_completion = emby_db::repo::playstate::is_played_to_completion(
            pos,
            run_time_ticks,
            body.played_to_completion,
        );
        state
            .inner
            .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
                kind: emby_core::webhook::PlaybackWebhookKind::Stop,
                user_id: playback_user,
                item_id,
                library_id,
                session_id: auth.session_id.clone(),
                device_id: auth.device_id.clone(),
                position_ticks: body.position_ticks,
                played_to_completion,
                play_session_id: body.play_session_id.clone(),
                media_source_id: body.media_source_id.clone(),
            });
        if !scrobble_already_completed && let Some(user_id) = playback_user {
            state
                .inner
                .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                    kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                    user_id,
                    item_id,
                    library_id,
                    session_id: auth.session_id.clone(),
                    play_session_id: body.play_session_id.clone(),
                    position_ticks: body.position_ticks,
                    run_time_ticks,
                    played_to_completion,
                });
        }
    }
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn mark_played(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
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
    emby_db::repo::playstate::mark_played_many(&state.db, user_id, &target_ids, now).await?;
    state.invalidate_user_media_read_cache(user_id).await;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::ItemUserData {
            kind: emby_core::webhook::ItemUserDataWebhookKind::MarkPlayed,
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
            played: true,
            occurred_at: now,
        });
    let data = build_user_item_data_json(&state, user_id, item_id).await?;
    Ok(Json(data))
}

pub(super) async fn mark_unplayed(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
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
    emby_db::repo::playstate::mark_unplayed_many(&state.db, user_id, &target_ids).await?;
    state.invalidate_user_media_read_cache(user_id).await;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::ItemUserData {
            kind: emby_core::webhook::ItemUserDataWebhookKind::MarkUnplayed,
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
            played: false,
            occurred_at: chrono::Utc::now(),
        });
    let data = build_user_item_data_json(&state, user_id, item_id).await?;
    Ok(Json(data))
}

pub(super) async fn report_user_playing(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<PlaybackReportQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    let remote_ip = extract_request_ip(&headers, connect_info);
    let device_name = extract_request_device_name(&headers);
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let item_id = parse_session_media_id(&state, &id_str).await?;
    let initial_item = require_item_access(&state, user_id, item_id).await?;
    let report = legacy_user_playback_report(body.as_deref(), &q, initial_item.public_id);
    let item = resolve_playback_media_item(
        &state,
        Some(user_id),
        item_id,
        report.media_source_id.as_deref(),
    )
    .await?
    .unwrap_or(initial_item);
    let play_method = resolve_reporting_play_method(
        &state,
        report.play_method.as_ref(),
        report.play_session_id.as_deref(),
        &auth.device_id,
        Some(item.id),
    );
    emby_db::repo::sessions::update_now_playing(
        &state.db,
        &auth.session_id,
        Some(item_id),
        report.position_ticks,
    )
    .await?;
    emby_db::repo::playstate::record_playback_started(&state.db, user_id, item_id, occurred_at)
        .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    state.cache_playback_runtime(
        &auth.session_id,
        item_id,
        item.id,
        Some(item.library_id),
        report.media_source_id.clone(),
        report.play_session_id.clone(),
        item.run_time_ticks,
        item.path.clone(),
    );
    trigger_clouddrive_prefetch_start(
        &state,
        &auth.session_id,
        report.play_session_id.clone(),
        item.path,
    );
    activity::record_playback_event(&state, &auth, user_id, item_id, true).await?;
    let _ = update_playback_runtime_state(&state, &auth.session_id, &report, true).await?;
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
            kind: emby_core::webhook::PlaybackWebhookKind::Start,
            user_id: Some(user_id),
            item_id: item.id,
            library_id: Some(item.library_id),
            session_id: auth.session_id.clone(),
            device_id: auth.device_id.clone(),
            position_ticks: report.position_ticks,
            played_to_completion: false,
            play_session_id: report.play_session_id.clone(),
            media_source_id: report.media_source_id.clone(),
        });
    state
        .inner
        .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
            kind: emby_core::scrobble::ScrobblePlaybackKind::Start,
            user_id,
            item_id: item.id,
            library_id: Some(item.library_id),
            session_id: auth.session_id.clone(),
            play_session_id: report.play_session_id.clone(),
            position_ticks: report.position_ticks,
            run_time_ticks: item.run_time_ticks,
            played_to_completion: false,
        });
    state.inner.emit_playback_reporting(
        emby_core::playback_reporting::PlaybackReportingEvent::Start {
            session_id: auth.session_id.clone(),
            user_id,
            logical_item_id: item_id,
            item_id: item.id,
            play_session_id: report.play_session_id.clone(),
            play_method,
            is_paused: effective_is_paused(&report).unwrap_or(false),
            client_name: auth.client_name.clone(),
            device_id: auth.device_id.clone(),
            device_name,
            remote_address: remote_ip,
            occurred_at,
        },
    );
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_user_stopped(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<PlaybackReportQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let item_id = parse_session_media_id(&state, &id_str).await?;
    let initial_item = require_item_access(&state, user_id, item_id).await?;
    let report = legacy_user_playback_report(body.as_deref(), &q, initial_item.public_id);
    let item = resolve_playback_media_item(
        &state,
        Some(user_id),
        item_id,
        report.media_source_id.as_deref(),
    )
    .await?
    .unwrap_or(initial_item);
    if let Some(play_session_id) = report
        .play_session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        state
            .transcode_manager
            .stop_for_device(play_session_id, &auth.device_id)
            .await;
    }
    let (matched_active, cached_stopped) = state.clear_playback_runtime_if_matches(
        &auth.session_id,
        Some(item_id),
        report.play_session_id.as_deref(),
    );
    let omit_ms = report
        .media_source_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty());
    let matching_cached = cached_stopped.filter(|snap| snap.item_id == item_id);
    let stopped_path = if omit_ms {
        matching_cached
            .as_ref()
            .and_then(|snap| snap.item_path.clone())
            .or_else(|| item.path.clone())
    } else {
        item.path.clone()
    };
    let resolved_item_id = if omit_ms {
        matching_cached
            .as_ref()
            .map(|snap| snap.resolved_item_id)
            .unwrap_or(item.id)
    } else {
        item.id
    };
    let effective_runtime = if omit_ms {
        matching_cached
            .as_ref()
            .and_then(|snap| snap.run_time_ticks)
            .or(item.run_time_ticks)
    } else {
        item.run_time_ticks
    };
    trigger_clouddrive_prefetch_stopped(
        &state,
        &auth.session_id,
        report.play_session_id.clone(),
        stopped_path,
    );
    emby_db::repo::playstate::record_playback_progress(
        &state.db,
        user_id,
        item_id,
        report.position_ticks.unwrap_or(0),
        effective_runtime,
        report.played_to_completion,
        occurred_at,
    )
    .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    activity::record_playback_event(&state, &auth, user_id, item_id, false).await?;
    if matched_active
        && emby_db::repo::sessions::clear_now_playing_if_matches(
            &state.db,
            &auth.session_id,
            Some(item_id),
        )
        .await?
    {
        update_session_runtime_state(&state, &auth.session_id, |session_state| {
            session_state.remove(PLAY_QUEUE_STATE_KEY);
            session_state.remove(PLAYER_STATE_KEY);
            session_state.remove(CURRENT_PLAYLIST_ITEM_ID_KEY);
        })
        .await?;
    }
    state.inner.emit_playback_reporting(
        emby_core::playback_reporting::PlaybackReportingEvent::Stop {
            session_id: auth.session_id.clone(),
            user_id,
            logical_item_id: Some(item_id),
            item_id: Some(resolved_item_id),
            play_session_id: report.play_session_id.clone(),
            occurred_at,
        },
    );
    let scrobble_already_completed = matching_cached
        .as_ref()
        .is_some_and(|snap| snap.scrobble_completion_sent);
    let played_to_completion = emby_db::repo::playstate::is_played_to_completion(
        report.position_ticks.unwrap_or(0),
        effective_runtime,
        report.played_to_completion,
    );
    state
        .inner
        .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
            kind: emby_core::webhook::PlaybackWebhookKind::Stop,
            user_id: Some(user_id),
            item_id: resolved_item_id,
            library_id: Some(item.library_id),
            session_id: auth.session_id.clone(),
            device_id: auth.device_id.clone(),
            position_ticks: report.position_ticks,
            played_to_completion,
            play_session_id: report.play_session_id.clone(),
            media_source_id: report.media_source_id.clone(),
        });
    if !scrobble_already_completed {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                user_id,
                item_id: resolved_item_id,
                library_id: Some(item.library_id),
                session_id: auth.session_id.clone(),
                play_session_id: report.play_session_id.clone(),
                position_ticks: report.position_ticks,
                run_time_ticks: effective_runtime,
                played_to_completion,
            });
    }
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_user_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    headers: axum::http::HeaderMap,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<PlaybackReportQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let occurred_at = chrono::Utc::now();
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
    let remote_ip = extract_request_ip(&headers, connect_info);
    let device_name = extract_request_device_name(&headers);
    let lifecycle_lock = state.playback_lifecycle_lock(&auth.session_id);
    let _lifecycle_guard = lifecycle_lock.lock().await;
    let item_id = parse_session_media_id(&state, &id_str).await?;
    let initial_item = require_item_access(&state, user_id, item_id).await?;
    let report = legacy_user_playback_report(body.as_deref(), &q, initial_item.public_id);
    if report
        .play_session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .is_none()
    {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'key')".into(),
        });
    }
    let omit_ms = report
        .media_source_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty());
    let cached_legacy = if omit_ms {
        state.cached_playback_runtime(&auth.session_id, item_id, None)
    } else {
        None
    };
    let (resolved_item_id, resolved_library_id, resolved_runtime, resolved_path) =
        if let Some(cached) = cached_legacy {
            state.bind_playback_runtime_play_session_id(
                &auth.session_id,
                item_id,
                report.play_session_id.as_deref(),
            );
            (
                cached.resolved_item_id,
                cached.library_id.unwrap_or(initial_item.library_id),
                cached.run_time_ticks.or(initial_item.run_time_ticks),
                cached.item_path.or(initial_item.path),
            )
        } else {
            let item = resolve_playback_media_item(
                &state,
                Some(user_id),
                item_id,
                report.media_source_id.as_deref(),
            )
            .await?
            .unwrap_or(initial_item);
            state.cache_playback_runtime(
                &auth.session_id,
                item_id,
                item.id,
                Some(item.library_id),
                report.media_source_id.clone(),
                report.play_session_id.clone(),
                item.run_time_ticks,
                item.path.clone(),
            );
            (item.id, item.library_id, item.run_time_ticks, item.path)
        };
    let play_method = resolve_reporting_play_method(
        &state,
        report.play_method.as_ref(),
        report.play_session_id.as_deref(),
        &auth.device_id,
        Some(resolved_item_id),
    );
    emby_db::repo::playstate::record_playback_progress(
        &state.db,
        user_id,
        item_id,
        report.position_ticks.unwrap_or(0),
        resolved_runtime,
        report.played_to_completion,
        occurred_at,
    )
    .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    emby_db::repo::sessions::update_now_playing(
        &state.db,
        &auth.session_id,
        Some(item_id),
        report.position_ticks,
    )
    .await?;
    trigger_clouddrive_prefetch_progress(
        &state,
        &auth.session_id,
        report.play_session_id.clone(),
        resolved_path,
        report.position_ticks.unwrap_or(0),
        resolved_runtime,
    );
    if report.played_to_completion == Some(true)
        && state.mark_playback_scrobble_completed(&auth.session_id, item_id)
    {
        state
            .inner
            .emit_scrobble(emby_core::scrobble::ScrobbleEvent::Playback {
                kind: emby_core::scrobble::ScrobblePlaybackKind::Stop,
                user_id,
                item_id: resolved_item_id,
                library_id: Some(resolved_library_id),
                session_id: auth.session_id.clone(),
                play_session_id: report.play_session_id.clone(),
                position_ticks: report.position_ticks,
                run_time_ticks: resolved_runtime,
                played_to_completion: true,
            });
    }
    let pause_transition =
        update_playback_runtime_state(&state, &auth.session_id, &report, false).await?;
    state.inner.emit_playback_reporting(
        emby_core::playback_reporting::PlaybackReportingEvent::Progress {
            session_id: auth.session_id.clone(),
            user_id,
            logical_item_id: Some(item_id),
            item_id: Some(resolved_item_id),
            play_session_id: report.play_session_id.clone(),
            play_method,
            is_paused: effective_is_paused(&report),
            client_name: auth.client_name.clone(),
            device_id: auth.device_id.clone(),
            device_name,
            remote_address: remote_ip,
            occurred_at,
        },
    );
    if let Some(transition) = pause_transition {
        let kind = match transition {
            PauseTransition::Paused => emby_core::webhook::PlaybackWebhookKind::Pause,
            PauseTransition::Unpaused => emby_core::webhook::PlaybackWebhookKind::Unpause,
        };
        state
            .inner
            .emit_webhook(emby_core::webhook::WebhookEvent::Playback {
                kind,
                user_id: Some(user_id),
                item_id: resolved_item_id,
                library_id: Some(resolved_library_id),
                session_id: auth.session_id.clone(),
                device_id: auth.device_id.clone(),
                position_ticks: report.position_ticks,
                played_to_completion: report.played_to_completion.unwrap_or(false),
                play_session_id: report.play_session_id.clone(),
                media_source_id: report.media_source_id.clone(),
            });
        if report.played_to_completion != Some(true)
            && !state.is_playback_scrobble_completed(&auth.session_id, item_id)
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
                    item_id: resolved_item_id,
                    library_id: Some(resolved_library_id),
                    session_id: auth.session_id.clone(),
                    play_session_id: report.play_session_id.clone(),
                    position_ticks: report.position_ticks,
                    run_time_ticks: resolved_runtime,
                    played_to_completion: report.played_to_completion.unwrap_or(false),
                });
        }
    }
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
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
    item_id: Uuid,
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
