use super::*;

pub(super) fn ensure_json_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("value was just made object")
}

pub(super) fn session_state_object(capabilities: &Value) -> Option<&Map<String, Value>> {
    capabilities
        .get(SESSION_STATE_KEY)
        .and_then(Value::as_object)
}

pub(super) fn session_state_object_mut(capabilities: &mut Value) -> &mut Map<String, Value> {
    let root = ensure_json_object(capabilities);
    let state = root
        .entry(SESSION_STATE_KEY.to_string())
        .or_insert_with(|| json!({}));
    ensure_json_object(state)
}

pub(super) fn session_player_state(row: &emby_db::models::SessionRow) -> Value {
    let mut player_state = json!({
        "CanSeek": false,
        "IsPaused": false,
        "IsMuted": false,
        "RepeatMode": "RepeatNone",
        "SleepTimerMode": "None",
        "SubtitleOffset": 0,
        "Shuffle": false,
        "PlaybackRate": 1,
    });
    if let Some(stored) = session_state_object(&row.capabilities)
        .and_then(|state| state.get(PLAYER_STATE_KEY))
        .and_then(Value::as_object)
    {
        ensure_json_object(&mut player_state).extend(stored.clone());
    }
    if let Some(position_ticks) = row.now_playing_position_ticks {
        ensure_json_object(&mut player_state).insert("PositionTicks".into(), json!(position_ticks));
    }
    player_state
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PauseTransition {
    Paused,
    Unpaused,
}

pub(super) fn effective_is_paused(report: &PlaybackProgressInfo) -> Option<bool> {
    if let Some(paused) = report.is_paused {
        return Some(paused);
    }
    match report.event_name.as_ref() {
        Some(emby_dto::enums::ProgressEvent::Pause) => Some(true),
        Some(emby_dto::enums::ProgressEvent::Unpause) => Some(false),
        _ => None,
    }
}

pub(super) fn write_player_state_runtime(
    session_state: &mut Map<String, Value>,
    report: &PlaybackProgressInfo,
) -> Option<PauseTransition> {
    let player_state = session_state
        .entry(PLAYER_STATE_KEY.to_string())
        .or_insert_with(|| json!({}));
    let player_state = ensure_json_object(player_state);
    let was_paused = player_state
        .get("IsPaused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut transition = None;
    if let Some(value) = report.can_seek {
        player_state.insert("CanSeek".into(), json!(value));
    }
    if let Some(value) = effective_is_paused(report) {
        player_state.insert("IsPaused".into(), json!(value));
        if !was_paused && value {
            transition = Some(PauseTransition::Paused);
        } else if was_paused && !value {
            transition = Some(PauseTransition::Unpaused);
        }
    }
    if let Some(value) = report.is_muted {
        player_state.insert("IsMuted".into(), json!(value));
    }
    if let Some(value) = report.volume_level {
        player_state.insert("VolumeLevel".into(), json!(value));
    }
    if let Some(value) = report.audio_stream_index {
        player_state.insert("AudioStreamIndex".into(), json!(value));
    }
    if let Some(value) = report.subtitle_stream_index {
        player_state.insert("SubtitleStreamIndex".into(), json!(value));
    }
    if let Some(value) = report.media_source_id.as_deref() {
        player_state.insert("MediaSourceId".into(), json!(value));
    }
    if let Some(value) = report.play_method.as_ref() {
        player_state.insert("PlayMethod".into(), json!(value));
    }
    if let Some(value) = report.repeat_mode.as_ref() {
        player_state.insert("RepeatMode".into(), json!(value));
    }
    if let Some(value) = report.sleep_timer_mode.as_deref() {
        player_state.insert("SleepTimerMode".into(), json!(value));
    }
    if let Some(value) = report.shuffle {
        player_state.insert("Shuffle".into(), json!(value));
    }
    if let Some(value) = report.subtitle_offset {
        player_state.insert("SubtitleOffset".into(), json!(value));
    }
    if let Some(value) = report.playback_rate {
        player_state.insert("PlaybackRate".into(), json!(value));
    }
    transition
}

pub(super) async fn update_playback_runtime_state(
    state: &ApiState,
    session_id: &str,
    report: &PlaybackProgressInfo,
    include_current_item_in_queue: bool,
) -> AppResult<Option<PauseTransition>> {
    let queue = match play_queue_from_report(report, include_current_item_in_queue) {
        Some(queue) => Some(publicize_play_queue(state, queue).await?),
        None => None,
    };
    let playlist_item_id = report
        .playlist_item_id
        .as_deref()
        .filter(|value| !value.is_empty());
    if queue.is_none() && playlist_item_id.is_none() && !has_player_state_update(report) {
        // PositionTicks is persisted by the dedicated batched progress writer.
        // Do not read and rewrite the complete capabilities JSON for a normal
        // time-update heartbeat that carries no other session state.
        return Ok(None);
    }
    let mut transition = None;
    update_session_runtime_state(state, session_id, |session_state| {
        if let Some(queue) = queue {
            write_play_queue_runtime(session_state, queue);
        }
        if let Some(playlist_item_id) = playlist_item_id {
            session_state.insert(
                CURRENT_PLAYLIST_ITEM_ID_KEY.to_string(),
                json!(playlist_item_id),
            );
        }
        transition = write_player_state_runtime(session_state, report);
    })
    .await?;
    Ok(transition)
}

pub(super) async fn publicize_play_queue(
    state: &ApiState,
    mut queue: PlayQueueRuntime,
) -> AppResult<PlayQueueRuntime> {
    let parsed_ids: Vec<Option<Uuid>> = queue
        .item_ids
        .iter()
        .map(|item_id| Uuid::parse_str(item_id).ok())
        .collect();
    let mut item_ids: Vec<Uuid> = parsed_ids.iter().flatten().copied().collect();
    item_ids.sort_unstable();
    item_ids.dedup();

    // Clients commonly include the full play queue in every heartbeat. Fetch
    // all internal IDs in one query instead of issuing one lookup per entry.
    let public_ids: HashMap<Uuid, String> = if item_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &item_ids)
            .await?
            .into_iter()
            .map(|item| (item.id, item.public_id.to_string()))
            .collect()
    };
    queue.item_ids = queue
        .item_ids
        .into_iter()
        .zip(parsed_ids)
        .map(|(item_id, parsed_id)| {
            parsed_id
                .and_then(|id| public_ids.get(&id).cloned())
                .unwrap_or(item_id)
        })
        .collect();
    Ok(queue)
}

pub(super) async fn publicize_control_command(
    state: &ApiState,
    command: &mut Value,
) -> AppResult<()> {
    let Some(root) = command.as_object_mut() else {
        return Ok(());
    };

    let mut item_ids: Vec<Uuid> = Vec::new();
    for key in ["ItemId", "ItemIds"] {
        let Some(value) = root.get(key) else {
            continue;
        };
        match value {
            Value::String(value) => item_ids.extend(Uuid::parse_str(value).ok()),
            Value::Array(values) => item_ids.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|value| Uuid::parse_str(value).ok()),
            ),
            _ => {}
        }
    }
    item_ids.sort_unstable();
    item_ids.dedup();
    let public_ids: HashMap<Uuid, String> = if item_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &item_ids)
            .await?
            .into_iter()
            .map(|item| (item.id, item.public_id.to_string()))
            .collect()
    };

    let public_item_id = |item_id: String| {
        Uuid::parse_str(&item_id)
            .ok()
            .and_then(|item_id| public_ids.get(&item_id).cloned())
            .unwrap_or(item_id)
    };
    for key in ["ItemId", "ItemIds"] {
        let Some(value) = root.remove(key) else {
            continue;
        };
        let rewritten = match value {
            Value::String(value) => Value::String(public_item_id(value)),
            Value::Array(values) => {
                let mut public_ids = Vec::with_capacity(values.len());
                for value in values {
                    match value {
                        Value::String(value) => {
                            let public_id = public_item_id(value);
                            public_ids.push(
                                public_id
                                    .parse::<i64>()
                                    .map(serde_json::Number::from)
                                    .map(Value::Number)
                                    .unwrap_or(Value::String(public_id)),
                            );
                        }
                        other => public_ids.push(other),
                    }
                }
                Value::Array(public_ids)
            }
            other => other,
        };
        root.insert(key.to_string(), rewritten);
    }
    Ok(())
}

pub(super) fn comma_list(value: Option<&str>) -> Option<Vec<String>> {
    value.map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    })
}

pub(super) fn value_to_i32(value: Option<&Value>) -> Option<i32> {
    value
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
}

pub(super) fn value_to_string_vec(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| item.as_i64().map(|value| value.to_string()))
                        .or_else(|| item.as_u64().map(|value| value.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn additional_users_from_capabilities(capabilities: &Value) -> Vec<Value> {
    session_state_object(capabilities)
        .and_then(|state| state.get(ADDITIONAL_USERS_STATE_KEY))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub(super) fn additional_users_contains(capabilities: &Value, user_id: Uuid) -> bool {
    additional_users_from_capabilities(capabilities)
        .iter()
        .any(|user| {
            user.get("UserId")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                == Some(user_id)
        })
}

pub(super) fn session_capability_strings(capabilities: &Value, name: &str) -> Vec<String> {
    json_string_vec(json_field(capabilities, name))
}

pub(super) fn session_capability_icon_url(capabilities: &Value) -> Option<String> {
    json_string(json_field(capabilities, "IconUrl"))
}

pub(super) fn can_access_session(
    auth: &AuthenticatedUser,
    row: &emby_db::models::SessionRow,
) -> bool {
    auth.is_admin
        || auth.session_id == row.id
        || row.user_id == Some(auth.user_id)
        || additional_users_contains(&row.capabilities, auth.user_id)
}

pub(super) async fn require_session_control(
    state: &ApiState,
    auth: &AuthenticatedUser,
    session_id: &str,
) -> AppResult<emby_db::models::SessionRow> {
    let row = emby_db::repo::sessions::get_by_id(&state.db, session_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Session not found".into()))?;
    if can_access_session(auth, &row) {
        return Ok(row);
    }
    let policy = emby_db::repo::users::get_by_id(&state.db, auth.user_id)
        .await?
        .map(|user| user.policy)
        .unwrap_or_else(|| json!({}));
    if policy
        .get("EnableRemoteControlOfOtherUsers")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(row);
    }
    Err(AppError::Forbidden(
        "Remote control of this session is not permitted".into(),
    ))
}

#[derive(Debug, Clone, Default)]
pub(super) struct PlayQueueRuntime {
    pub(super) item_ids: Vec<String>,
    pub(super) playlist_item_ids: Vec<String>,
    pub(super) playlist_index: i32,
    pub(super) playlist_length: i32,
}

pub(super) fn play_queue_runtime(row: &emby_db::models::SessionRow) -> PlayQueueRuntime {
    let stored = session_state_object(&row.capabilities)
        .and_then(|state| state.get(PLAY_QUEUE_STATE_KEY).and_then(Value::as_object));
    let mut item_ids = value_to_string_vec(stored.and_then(|queue| queue.get("ItemIds")));
    if item_ids.is_empty() {
        if let Some(item_id) = row.now_playing_item_id {
            // `now_playing_item_id` is an internal foreign key. It is only a
            // fallback for legacy sessions; normal reports already keep the
            // public ID in runtime state and are emitted unchanged.
            item_ids.push(item_id.to_string());
        }
    }
    let playlist_item_ids =
        value_to_string_vec(stored.and_then(|queue| queue.get("PlaylistItemIds")));
    let playlist_index = value_to_i32(stored.and_then(|queue| queue.get("PlaylistIndex")))
        .unwrap_or(0)
        .max(0);
    let playlist_length = value_to_i32(stored.and_then(|queue| queue.get("PlaylistLength")))
        .unwrap_or(item_ids.len() as i32)
        .max(item_ids.len() as i32)
        .max(0);

    PlayQueueRuntime {
        item_ids,
        playlist_item_ids,
        playlist_index,
        playlist_length,
    }
}

pub(super) fn queue_item_id_to_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_i64().map(|id| id.to_string()))
        .or_else(|| value.as_u64().map(|id| id.to_string()))
}

pub(super) fn play_queue_from_report(
    report: &PlaybackProgressInfo,
    include_current_item: bool,
) -> Option<PlayQueueRuntime> {
    let mut item_ids = Vec::new();
    let mut playlist_item_ids = Vec::new();

    for queue_item in &report.now_playing_queue {
        if let Some(item_id) = queue_item_id_to_string(&queue_item.id) {
            item_ids.push(item_id);
            if let Some(playlist_item_id) = queue_item.playlist_item_id.as_deref() {
                playlist_item_ids.push(playlist_item_id.to_string());
            }
        }
    }

    if item_ids.is_empty() && include_current_item {
        if let Some(item_id) = report.item_id.as_deref().filter(|value| !value.is_empty()) {
            item_ids.push(item_id.to_string());
        }
    }
    if playlist_item_ids.is_empty() {
        playlist_item_ids = report.playlist_item_ids.clone();
    }

    let playlist_index = report.playlist_index.unwrap_or(0).max(0);
    let playlist_length = report
        .playlist_length
        .unwrap_or(item_ids.len() as i32)
        .max(item_ids.len() as i32)
        .max(0);

    if item_ids.is_empty()
        && playlist_item_ids.is_empty()
        && report.playlist_index.is_none()
        && report.playlist_length.is_none()
    {
        return None;
    }

    Some(PlayQueueRuntime {
        item_ids,
        playlist_item_ids,
        playlist_index,
        playlist_length,
    })
}

pub(super) fn has_player_state_update(report: &PlaybackProgressInfo) -> bool {
    report.can_seek.is_some()
        || effective_is_paused(report).is_some()
        || report.is_muted.is_some()
        || report.volume_level.is_some()
        || report.audio_stream_index.is_some()
        || report.subtitle_stream_index.is_some()
        || report.media_source_id.is_some()
        || report.play_method.is_some()
        || report.repeat_mode.is_some()
        || report.sleep_timer_mode.is_some()
        || report.shuffle.is_some()
        || report.subtitle_offset.is_some()
        || report.playback_rate.is_some()
}

pub(super) fn write_play_queue_runtime(
    session_state: &mut Map<String, Value>,
    queue: PlayQueueRuntime,
) {
    session_state.insert(
        PLAY_QUEUE_STATE_KEY.to_string(),
        json!({
            "ItemIds": queue.item_ids,
            "PlaylistItemIds": queue.playlist_item_ids,
            "PlaylistIndex": queue.playlist_index,
            "PlaylistLength": queue.playlist_length,
        }),
    );
}

pub(super) async fn update_session_runtime_state<F>(
    state: &ApiState,
    session_id: &str,
    update: F,
) -> AppResult<()>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let runtime_lock = state.session_runtime_lock(session_id);
    let _runtime_guard = runtime_lock.lock().await;
    let mut capabilities = match state.cached_session_capabilities(session_id) {
        Some(capabilities) => capabilities,
        None => {
            let Some(row) = emby_db::repo::sessions::get_by_id(&state.db, session_id).await? else {
                return Ok(());
            };
            let capabilities = row.capabilities;
            state.cache_session_capabilities(session_id, capabilities.clone());
            capabilities
        }
    };
    let previous = capabilities.clone();
    update(session_state_object_mut(&mut capabilities));
    if capabilities == previous {
        return Ok(());
    }
    emby_db::repo::sessions::update_capabilities(&state.db, session_id, &capabilities).await?;
    state.cache_session_capabilities(session_id, capabilities);
    Ok(())
}

pub(super) async fn update_session_capabilities_value(
    state: &ApiState,
    session_id: &str,
    mut capabilities: Value,
) -> AppResult<()> {
    let runtime_lock = state.session_runtime_lock(session_id);
    let _runtime_guard = runtime_lock.lock().await;
    let current_capabilities = match state.cached_session_capabilities(session_id) {
        Some(capabilities) => capabilities,
        None => {
            let Some(row) = emby_db::repo::sessions::get_by_id(&state.db, session_id).await? else {
                return Ok(());
            };
            row.capabilities
        }
    };
    if let Some(runtime_state) = current_capabilities.get(SESSION_STATE_KEY).cloned() {
        ensure_json_object(&mut capabilities).insert(SESSION_STATE_KEY.into(), runtime_state);
    }
    if capabilities == current_capabilities {
        return Ok(());
    }
    emby_db::repo::sessions::update_capabilities(&state.db, session_id, &capabilities).await?;
    state.cache_session_capabilities(session_id, capabilities);
    state.invalidate_active_sessions_snapshot();
    Ok(())
}

pub(super) fn send_session_ws_message(
    state: &ApiState,
    session_id: &str,
    message_type: &str,
    data: Value,
) {
    let message = WsMessage {
        message_type: message_type.into(),
        data,
        message_id: Uuid::new_v4().simple().to_string(),
    };
    let Ok(message) = serde_json::to_string(&message) else {
        return;
    };
    if let Some(connection) = state.ws_connections.get(session_id) {
        let _ = connection.tx.send(message);
    }
}

pub(super) fn broadcast_general_command(
    state: &ApiState,
    session_id: &str,
    controlling_user_id: Uuid,
    name: &str,
    arguments: Value,
) {
    send_session_ws_message(
        state,
        session_id,
        "GeneralCommand",
        json!({
            "Id": session_id,
            "ControllingUserId": controlling_user_id.simple().to_string(),
            "Name": name,
            "Arguments": arguments,
        }),
    );
}

pub(super) fn send_direct_general_command(
    state: &ApiState,
    session_id: &str,
    name: &str,
    arguments: Value,
) {
    send_session_ws_message(
        state,
        session_id,
        "GeneralCommand",
        json!({
            "Name": name,
            "Arguments": arguments,
        }),
    );
}

pub(super) fn send_control_general_command(
    state: &ApiState,
    session_id: &str,
    controlling_user_id: Uuid,
    name: &str,
) {
    send_session_ws_message(
        state,
        session_id,
        "GeneralCommand",
        json!({
            "Name": name,
            "Arguments": {},
            "ControllingUserId": controlling_user_id.simple().to_string(),
        }),
    );
}

pub(super) fn send_playstate_command(
    state: &ApiState,
    session_id: &str,
    controlling_user_id: Uuid,
    command: &str,
    mut data: Value,
) {
    let root = ensure_json_object(&mut data);
    root.insert("Id".into(), json!(session_id));
    root.insert("Command".into(), json!(command));
    root.insert(
        "ControllingUserId".into(),
        json!(controlling_user_id.simple().to_string()),
    );
    send_session_ws_message(state, session_id, "Playstate", data);
}

pub(super) fn send_play_command(
    state: &ApiState,
    session_id: &str,
    controlling_user_id: Uuid,
    mut data: Value,
) {
    let root = ensure_json_object(&mut data);
    root.insert("Id".into(), json!(session_id));
    root.insert(
        "ControllingUserId".into(),
        json!(controlling_user_id.simple().to_string()),
    );
    send_session_ws_message(state, session_id, "Play", data);
}

pub(crate) fn subscribe_sessions(state: &ApiState) -> tokio::sync::broadcast::Receiver<String> {
    let (receiver, worker) = state.session_updates.subscribe();
    if let Some(changes) = worker {
        tokio::spawn(publish_sessions(state.clone(), changes));
    }
    receiver
}

async fn publish_sessions(state: ApiState, mut changes: tokio::sync::watch::Receiver<u64>) {
    use tokio::time::{Duration, MissedTickBehavior, interval};

    let updates = &state.session_updates;
    let mut refresh = interval(Duration::from_secs(30));
    let mut limit = interval(Duration::from_millis(500));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    limit.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = updates.messages.closed() => {
                if updates.retire_if_idle() {
                    return;
                }
                continue;
            }
            _ = changes.changed() => {}
            _ = refresh.tick() => {}
        }
        // Coalesce a burst into one tick. Writes during assembly stay pending.
        limit.tick().await;
        changes.borrow_and_update();
        if state.ws_admin_broadcast_tx.receiver_count() == 0
            || updates.messages.receiver_count() == 0
        {
            continue;
        }
        if let Err(error) = send_sessions_snapshot(&state).await {
            tracing::warn!(%error, "Cannot load or assemble WebSocket sessions");
        }
    }
}

async fn send_sessions_snapshot(state: &ApiState) -> AppResult<()> {
    let messages = &state.session_updates.messages;
    let rows = state.active_sessions_snapshot().await?;
    if messages.receiver_count() == 0 {
        return Ok(());
    }
    let sessions = session_rows_to_emby_json(state, &rows).await?;
    if messages.receiver_count() == 0 {
        return Ok(());
    }
    let message = WsMessage {
        message_type: "Sessions".into(),
        data: Value::Array(sessions),
        message_id: Uuid::new_v4().simple().to_string(),
    };
    let json = serde_json::to_string(&message)
        .map_err(|error| AppError::InternalError(format!("Cannot serialize sessions: {error}")))?;
    let _ = messages.send(json);
    Ok(())
}

pub(super) fn session_row_to_emby_json(
    state: &ApiState,
    row: &emby_db::models::SessionRow,
    user_names: &HashMap<Uuid, String>,
    now_playing_items: &HashMap<Uuid, emby_db::models::MediaItemRow>,
    device_internal_ids: &HashMap<String, i64>,
) -> Value {
    let user_name = row
        .user_id
        .and_then(|user_id| user_names.get(&user_id))
        .cloned()
        .unwrap_or_default();
    let now_playing_item = row.now_playing_item_id.and_then(|item_id| {
        now_playing_items.get(&item_id).and_then(|item| {
            serde_json::to_value(row_to_dto_with_server_id(
                item.clone(),
                Some(&state.config.server_id),
            ))
            .inspect_err(|error| {
                tracing::warn!(%item_id, %error, "Cannot serialize now-playing item");
            })
            .ok()
        })
    });
    let queue = play_queue_runtime(row);
    let additional_users = additional_users_from_capabilities(&row.capabilities);
    let playable_media_types = session_capability_strings(&row.capabilities, "PlayableMediaTypes");
    let supported_commands = session_capability_strings(&row.capabilities, "SupportedCommands");
    let internal_device_id = device_internal_ids
        .get(&row.device_id)
        .copied()
        .unwrap_or_else(|| stable_numeric_id(&row.device_id));
    let play_state = session_player_state(row);
    let supports_remote_control = row
        .capabilities
        .get("SupportsMediaControl")
        .or_else(|| row.capabilities.get("supportsMediaControl"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut session = json!({
        "PlayState": play_state,
        "AdditionalUsers": additional_users,
        "RemoteEndPoint": row.remote_end_point.clone().unwrap_or_default(),
        "Protocol": "HTTP/1.1",
        "PlayableMediaTypes": playable_media_types,
        "PlaylistIndex": queue.playlist_index,
        "PlaylistLength": queue.playlist_length,
        "Id": row.id,
        "ServerId": state.config.server_id,
        "Client": row.client_name.clone().unwrap_or_default(),
        "LastActivityDate": emby_date(row.last_activity_date),
        "DeviceName": row.device_name.clone().unwrap_or_default(),
        "InternalDeviceId": internal_device_id,
        "DeviceId": row.device_id,
        "ApplicationVersion": row.app_version.clone().or_else(|| row.client_version.clone()).unwrap_or_default(),
        "SupportedCommands": supported_commands,
        "SupportsRemoteControl": supports_remote_control,
    });
    if let Some(icon_url) = session_capability_icon_url(&row.capabilities) {
        session["AppIconUrl"] = json!(icon_url);
    }
    if let Some(user_id) = row.user_id {
        session["UserId"] = json!(user_id.simple().to_string());
        session["UserName"] = json!(user_name);
    }
    if let Some(playlist_item_id) = session_state_object(&row.capabilities)
        .and_then(|state| state.get(CURRENT_PLAYLIST_ITEM_ID_KEY))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        session["PlaylistItemId"] = json!(playlist_item_id);
    }
    if let Some(item) = now_playing_item {
        session["NowPlayingItem"] = item;
    }
    session
}

pub(super) async fn session_rows_to_emby_json(
    state: &ApiState,
    rows: &[emby_db::models::SessionRow],
) -> AppResult<Vec<Value>> {
    let user_ids: Vec<Uuid> = rows.iter().filter_map(|row| row.user_id).collect();
    let user_names = emby_db::repo::users::get_names_by_ids(&state.db, &user_ids)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();

    let item_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| row.now_playing_item_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let now_playing_items = if item_ids.is_empty() {
        HashMap::new()
    } else {
        emby_db::repo::items::get_by_ids(&state.db, &item_ids)
            .await?
            .into_iter()
            .map(|item| (item.id, item))
            .collect()
    };

    let device_ids: Vec<String> = rows
        .iter()
        .map(|row| row.device_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let device_internal_ids =
        emby_db::repo::devices::internal_ids_by_reported_ids(&state.db, &device_ids).await?;

    Ok(rows
        .iter()
        .map(|row| {
            session_row_to_emby_json(
                state,
                row,
                &user_names,
                &now_playing_items,
                &device_internal_ids,
            )
        })
        .collect())
}
