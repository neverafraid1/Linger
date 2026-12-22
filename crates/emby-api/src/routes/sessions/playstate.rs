use super::*;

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
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let body = merge_playback_report(parse_playback_body(body)?, &q);
    let playback_user = playback_user_id(&auth, q.user_id.as_deref())?;
    tracing::info!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        is_paused = body.is_paused.unwrap_or(false),
        "playback started report"
    );
    if let Some(item_id_str) = &body.item_id {
        if let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await? {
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
                    chrono::Utc::now(),
                )
                .await?;
                state.invalidate_user_media_read_cache(user_id).await;
                activity::record_playback_event(&state, &auth, user_id, item_id, true).await?;
            }
            let item_runtime = item.as_ref().and_then(|item| item.run_time_ticks);
            let item_path = item.and_then(|item| item.path);
            state.cache_playback_runtime(
                &auth.session_id,
                item_id,
                body.media_source_id.clone(),
                item_runtime,
                item_path.clone(),
            );
            trigger_clouddrive_prefetch_start(
                &state,
                &auth.session_id,
                body.play_session_id.clone(),
                item_path,
            );
        }
    }
    update_playback_runtime_state(&state, &auth.session_id, &body, true).await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let body = merge_playback_report(parse_playback_body(body)?, &q);
    let playback_user = playback_user_id(&auth, q.user_id.as_deref())?;
    tracing::debug!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        is_paused = body.is_paused.unwrap_or(false),
        event = ?body.event_name,
        "playback progress report"
    );
    if let Some(item_id_str) = &body.item_id {
        if let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await? {
            // Playback start already authorizes the item and caches its runtime
            // (including `Some(None)` for unprobed remote STRM items). If a
            // client skips `/Sessions/Playing` and goes straight to `/Progress`,
            // authorize once on cache miss, cache the runtime, and mark the
            // session's now-playing item so batched progress persists reliably.
            let pos = body.position_ticks.unwrap_or(0);
            let (run_time_ticks, item_path) = match state.cached_playback_runtime(
                &auth.session_id,
                item_id,
                body.media_source_id.as_deref(),
            ) {
                Some(cached) => cached,
                None => {
                    let item = resolve_playback_media_item(
                        &state,
                        playback_user,
                        item_id,
                        body.media_source_id.as_deref(),
                    )
                    .await?;
                    let runtime = item.as_ref().and_then(|item| item.run_time_ticks);
                    let path = item.and_then(|item| item.path);
                    state.cache_playback_runtime(
                        &auth.session_id,
                        item_id,
                        body.media_source_id.clone(),
                        runtime,
                        path.clone(),
                    );
                    emby_db::repo::sessions::update_now_playing(
                        &state.db,
                        &auth.session_id,
                        Some(item_id),
                        Some(pos),
                    )
                    .await?;
                    (runtime, path)
                }
            };
            trigger_clouddrive_prefetch_progress(
                &state,
                &auth.session_id,
                body.play_session_id.clone(),
                item_path,
                pos,
                run_time_ticks,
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
                    run_time_ticks,
                    Some(true),
                    chrono::Utc::now(),
                )
                .await?;
                state.invalidate_user_media_read_cache(user_id).await;
            } else if pos > 0
                && let Err(error) = state.playback_progress_tx.try_send(PlaybackProgressUpdate {
                    session_id: auth.session_id.clone(),
                    user_id: playback_user.unwrap_or(Uuid::nil()),
                    item_id,
                    position_ticks: pos,
                    run_time_ticks,
                    played_to_completion: body.played_to_completion,
                    reported_at: chrono::Utc::now(),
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
    }
    update_playback_runtime_state(&state, &auth.session_id, &body, false).await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn ping_playback(
    Query(query): Query<PlaybackPingQuery>,
) -> AppResult<impl IntoResponse> {
    // Emby accepts this as a query-only heartbeat. In particular, it must not
    // require a JSON body because several playback clients send no body here.
    let _play_session_id = required_play_session_id(&query)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_playback_stopped(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlaybackReportQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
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
    tracing::info!(
        item_id = ?body.item_id,
        position_ticks = ?body.position_ticks,
        "playback stopped report"
    );
    let mut stopped_item_path: Option<String> = None;
    if let Some(item_id_str) = &body.item_id {
        if let Some(item_id) = resolve_playback_report_item_id(&state, item_id_str).await? {
            let cached_stopped = state.clear_playback_runtime(&auth.session_id);
            let item = resolve_playback_media_item(
                &state,
                playback_user,
                item_id,
                body.media_source_id.as_deref(),
            )
            .await?;
            // Prefer the exact version path recorded at Start when Stop omits MediaSourceId.
            stopped_item_path = if body
                .media_source_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                cached_stopped
                    .filter(|(cached_id, _)| *cached_id == item_id)
                    .and_then(|(_, path)| path)
                    .or_else(|| item.as_ref().and_then(|item| item.path.clone()))
            } else {
                item.as_ref().and_then(|item| item.path.clone())
            };
            let pos = body.position_ticks.unwrap_or(0);
            if let Some(user_id) = playback_user {
                emby_db::repo::playstate::record_playback_progress(
                    &state.db,
                    user_id,
                    item_id,
                    pos,
                    item.as_ref().and_then(|item| item.run_time_ticks),
                    body.played_to_completion,
                    chrono::Utc::now(),
                )
                .await?;
                state.invalidate_user_media_read_cache(user_id).await;
                activity::record_playback_event(&state, &auth, user_id, item_id, false).await?;
            }
        }
    } else {
        stopped_item_path = state
            .clear_playback_runtime(&auth.session_id)
            .and_then(|(_, path)| path);
    }
    trigger_clouddrive_prefetch_stopped(
        &state,
        &auth.session_id,
        body.play_session_id.clone(),
        stopped_item_path,
    );
    emby_db::repo::sessions::update_now_playing(&state.db, &auth.session_id, None, None).await?;
    update_session_runtime_state(&state, &auth.session_id, |session_state| {
        session_state.remove(PLAY_QUEUE_STATE_KEY);
        session_state.remove(PLAYER_STATE_KEY);
        session_state.remove(CURRENT_PLAYLIST_ITEM_ID_KEY);
    })
    .await?;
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
    emby_db::repo::playstate::mark_played_many(&state.db, user_id, &target_ids, chrono::Utc::now())
        .await?;
    state.invalidate_user_media_read_cache(user_id).await;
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
    let data = build_user_item_data_json(&state, user_id, item_id).await?;
    Ok(Json(data))
}

pub(super) async fn report_user_playing(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<PlaybackReportQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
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
    emby_db::repo::sessions::update_now_playing(
        &state.db,
        &auth.session_id,
        Some(item_id),
        report.position_ticks,
    )
    .await?;
    emby_db::repo::playstate::record_playback_started(
        &state.db,
        user_id,
        item_id,
        chrono::Utc::now(),
    )
    .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    state.cache_playback_runtime(
        &auth.session_id,
        item_id,
        report.media_source_id.clone(),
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
    update_playback_runtime_state(&state, &auth.session_id, &report, true).await?;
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
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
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
    let cached_stopped = state.clear_playback_runtime(&auth.session_id);
    let stopped_path = if report
        .media_source_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        cached_stopped
            .filter(|(cached_id, _)| *cached_id == item_id)
            .and_then(|(_, path)| path)
            .or_else(|| item.path.clone())
    } else {
        item.path.clone()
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
        item.run_time_ticks,
        report.played_to_completion,
        chrono::Utc::now(),
    )
    .await?;
    state.invalidate_user_media_read_cache(user_id).await;
    activity::record_playback_event(&state, &auth, user_id, item_id, false).await?;
    emby_db::repo::sessions::update_now_playing(&state.db, &auth.session_id, None, None).await?;
    update_session_runtime_state(&state, &auth.session_id, |session_state| {
        session_state.remove(PLAY_QUEUE_STATE_KEY);
        session_state.remove(PLAYER_STATE_KEY);
        session_state.remove(CURRENT_PLAYLIST_ITEM_ID_KEY);
    })
    .await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn report_user_progress(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((user_id_str, id_str)): Path<(String, String)>,
    Query(q): Query<PlaybackReportQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let user_id = Uuid::parse_str(&user_id_str)
        .map_err(|_| AppError::ValidationError("Invalid user ID".into()))?;
    if !auth.is_admin && auth.user_id != user_id {
        return Err(AppError::Forbidden(
            "Cannot update another user's data".into(),
        ));
    }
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
    emby_db::repo::playstate::record_playback_progress(
        &state.db,
        user_id,
        item_id,
        report.position_ticks.unwrap_or(0),
        item.run_time_ticks,
        report.played_to_completion,
        chrono::Utc::now(),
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
        item.path,
        report.position_ticks.unwrap_or(0),
        item.run_time_ticks,
    );
    update_playback_runtime_state(&state, &auth.session_id, &report, false).await?;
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
    require_item_access(&state, user_id, item_id).await?;
    let playback_position = body
        .get("PlaybackPositionTicks")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let played = body
        .get("Played")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let play_count = body
        .get("PlayCount")
        .and_then(|value| value.as_i64())
        .and_then(|value| i32::try_from(value).ok());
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
