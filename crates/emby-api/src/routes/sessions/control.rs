use super::*;

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct SessionsQuery {
    /// 过滤：只返回可被该用户控制的 session
    pub(super) controllable_by_user_id: Option<String>,
    pub(super) device_id: Option<String>,
    /// 过滤指定 session id
    pub(super) id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct CapabilitiesQuery {
    pub(super) id: Option<String>,
    pub(super) playable_media_types: Option<String>,
    pub(super) supported_commands: Option<String>,
    pub(super) supports_media_control: Option<bool>,
    pub(super) supports_sync: Option<bool>,
}

#[cfg(test)]
mod capabilities_query_tests {
    use super::CapabilitiesQuery;

    #[test]
    fn parses_emby_capabilities_query_parameters() {
        let query: CapabilitiesQuery = serde_urlencoded::from_str(
            "Id=abcdef&PlayableMediaTypes=Video&SupportedCommands=DisplayMessage%2CDisplayContent&SupportsMediaControl=true&SupportsSync=false",
        )
        .unwrap();

        assert_eq!(query.id.as_deref(), Some("abcdef"));
        assert_eq!(query.playable_media_types.as_deref(), Some("Video"));
        assert_eq!(
            query.supported_commands.as_deref(),
            Some("DisplayMessage,DisplayContent")
        );
        assert_eq!(query.supports_media_control, Some(true));
        assert_eq!(query.supports_sync, Some(false));
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlayQueueQuery {
    pub(super) id: Option<String>,
    pub(super) device_id: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlayInstructionQuery {
    pub(super) item_ids: Option<String>,
    pub(super) start_position_ticks: Option<i64>,
    pub(super) play_command: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct ViewingQuery {
    pub(super) item_type: Option<String>,
    pub(super) item_id: Option<String>,
    pub(super) item_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlaybackReportQuery {
    pub(super) user_id: Option<String>,
    pub(super) item_id: Option<String>,
    pub(super) media_source_id: Option<String>,
    pub(super) position_ticks: Option<i64>,
    pub(super) played_to_completion: Option<bool>,
    pub(super) can_seek: Option<bool>,
    pub(super) is_paused: Option<bool>,
    pub(super) is_muted: Option<bool>,
    pub(super) audio_stream_index: Option<i32>,
    pub(super) subtitle_stream_index: Option<i32>,
    pub(super) volume_level: Option<i32>,
    pub(super) play_method: Option<String>,
    pub(super) play_session_id: Option<String>,
    pub(super) repeat_mode: Option<String>,
    pub(super) subtitle_offset: Option<i32>,
    pub(super) playback_rate: Option<f64>,
    pub(super) event_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlaybackPingQuery {
    pub(super) play_session_id: Option<String>,
}

pub(super) fn required_play_session_id(query: &PlaybackPingQuery) -> AppResult<&str> {
    query
        .play_session_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'key')".into(),
        })
}

pub(super) fn merge_playback_report(
    mut body: PlaybackProgressInfo,
    query: &PlaybackReportQuery,
) -> PlaybackProgressInfo {
    if body.item_id.is_none() {
        body.item_id = query.item_id.clone();
    }
    if body.media_source_id.is_none() {
        body.media_source_id = query.media_source_id.clone();
    }
    if body.position_ticks.is_none() {
        body.position_ticks = query.position_ticks;
    }
    if body.played_to_completion.is_none() {
        body.played_to_completion = query.played_to_completion;
    }
    let play_session_id = [
        body.play_session_id.as_deref(),
        query.play_session_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|id| !id.is_empty())
    .map(str::to_owned);
    body.play_session_id = play_session_id;
    if let Some(paused) = query.is_paused {
        body.is_paused = Some(paused);
    }
    if let Some(can_seek) = query.can_seek {
        body.can_seek = Some(can_seek);
    }
    if let Some(is_muted) = query.is_muted {
        body.is_muted = Some(is_muted);
    }
    if let Some(audio_stream_index) = query.audio_stream_index {
        body.audio_stream_index = Some(audio_stream_index);
    }
    if let Some(subtitle_stream_index) = query.subtitle_stream_index {
        body.subtitle_stream_index = Some(subtitle_stream_index);
    }
    if let Some(volume_level) = query.volume_level {
        body.volume_level = Some(volume_level);
    }
    if body.play_method.is_none() {
        body.play_method = query.play_method.as_deref().and_then(parse_play_method);
    }
    if body.repeat_mode.is_none() {
        body.repeat_mode = query.repeat_mode.as_deref().and_then(parse_repeat_mode);
    }
    if let Some(subtitle_offset) = query.subtitle_offset {
        body.subtitle_offset = Some(subtitle_offset);
    }
    if let Some(playback_rate) = query.playback_rate {
        body.playback_rate = Some(playback_rate);
    }
    if body.event_name.is_none() {
        body.event_name = query.event_name.as_deref().and_then(parse_progress_event);
    }
    body
}

pub(super) fn legacy_user_playback_report(
    body: PlaybackProgressInfo,
    query: &PlaybackReportQuery,
    public_item_id: i64,
) -> PlaybackProgressInfo {
    let mut report = merge_playback_report(body, query);
    report.item_id = Some(public_item_id.to_string());
    // Emby reports this legacy endpoint as direct play when the client has
    // supplied a concrete media source but omitted an explicit PlayMethod.
    if report.play_method.is_none() && report.media_source_id.is_some() {
        report.play_method = Some(emby_dto::enums::PlayMethod::DirectPlay);
    }
    report
}

pub(super) fn parse_progress_event(value: &str) -> Option<emby_dto::enums::ProgressEvent> {
    match normalize_enum_value(value).as_str() {
        "timeupdate" => Some(emby_dto::enums::ProgressEvent::TimeUpdate),
        "pause" => Some(emby_dto::enums::ProgressEvent::Pause),
        "unpause" => Some(emby_dto::enums::ProgressEvent::Unpause),
        "volumechange" => Some(emby_dto::enums::ProgressEvent::VolumeChange),
        "repeatmodechange" => Some(emby_dto::enums::ProgressEvent::RepeatModeChange),
        "audiotrackchange" => Some(emby_dto::enums::ProgressEvent::AudioTrackChange),
        "subtitletrackchange" => Some(emby_dto::enums::ProgressEvent::SubtitleTrackChange),
        "playlistitemmove" => Some(emby_dto::enums::ProgressEvent::PlaylistItemMove),
        "playlistitemremove" => Some(emby_dto::enums::ProgressEvent::PlaylistItemRemove),
        "playlistitemadd" => Some(emby_dto::enums::ProgressEvent::PlaylistItemAdd),
        "qualitychange" => Some(emby_dto::enums::ProgressEvent::QualityChange),
        "statechange" => Some(emby_dto::enums::ProgressEvent::StateChange),
        "subtitleoffsetchange" => Some(emby_dto::enums::ProgressEvent::SubtitleOffsetChange),
        "playbackratechange" => Some(emby_dto::enums::ProgressEvent::PlaybackRateChange),
        "shufflechange" => Some(emby_dto::enums::ProgressEvent::ShuffleChange),
        "sleeptimerchange" => Some(emby_dto::enums::ProgressEvent::SleepTimerChange),
        _ => None,
    }
}

pub(super) fn parse_play_method(value: &str) -> Option<emby_dto::enums::PlayMethod> {
    match normalize_enum_value(value).as_str() {
        "directplay" => Some(emby_dto::enums::PlayMethod::DirectPlay),
        "directstream" => Some(emby_dto::enums::PlayMethod::DirectStream),
        "transcode" => Some(emby_dto::enums::PlayMethod::Transcode),
        _ => None,
    }
}

pub(super) fn parse_repeat_mode(value: &str) -> Option<emby_dto::enums::RepeatMode> {
    match normalize_enum_value(value).as_str() {
        "repeatnone" | "none" => Some(emby_dto::enums::RepeatMode::RepeatNone),
        "repeatall" | "all" => Some(emby_dto::enums::RepeatMode::RepeatAll),
        "repeatone" | "one" => Some(emby_dto::enums::RepeatMode::RepeatOne),
        _ => None,
    }
}

pub(super) fn normalize_enum_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn json_field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

pub(super) fn json_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => (!value.is_empty()).then(|| value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

pub(super) fn json_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(value) => value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| value.as_f64().map(|value| value as i64)),
        Value::String(value) => value.trim().parse().ok(),
        _ => None,
    }
}

pub(super) fn json_i32(value: Option<&Value>) -> Option<i32> {
    json_i64(value).and_then(|value| i32::try_from(value).ok())
}

pub(super) fn json_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).or_else(|| {
        value
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<f64>().ok())
    })
}

pub(super) fn json_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(value) => Some(*value),
        Value::Number(value) => value.as_i64().map(|value| value != 0),
        Value::String(value) => match normalize_enum_value(value).as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn json_string_vec(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| json_string(Some(value)))
            .collect(),
        Some(Value::String(value)) => value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Unlike capability lists, playlist IDs are positional. Empty slots must
/// survive parsing, JSON storage and reading the queue back.
pub(super) fn playlist_id_slots(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(ids)) => ids
            .iter()
            .map(|id| json_string(Some(id)).unwrap_or_default())
            .collect(),
        Some(Value::String(ids)) => ids.split(',').map(|id| id.trim().to_owned()).collect(),
        _ => Vec::new(),
    }
}

pub(super) fn parse_queue_items(value: Option<&Value>) -> Vec<QueueItem> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        // Keep one slot per input entry until positional IDs have been matched.
        .map(|item| QueueItem {
            id: if item.is_object() {
                json_field(item, "Id")
                    .or_else(|| json_field(item, "ItemId"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                item.clone()
            },
            playlist_item_id: json_string(json_field(item, "PlaylistItemId")),
        })
        .collect()
}

pub(super) fn playback_report_from_value(value: Value) -> PlaybackProgressInfo {
    if !value.is_object() {
        return PlaybackProgressInfo::default();
    }
    PlaybackProgressInfo {
        can_seek: json_bool(json_field(&value, "CanSeek")),
        now_playing_queue: parse_queue_items(json_field(&value, "NowPlayingQueue")),
        playlist_item_id: json_string(json_field(&value, "PlaylistItemId")),
        item_id: json_string(json_field(&value, "ItemId")),
        session_id: json_string(json_field(&value, "SessionId")),
        media_source_id: json_string(json_field(&value, "MediaSourceId")),
        position_ticks: json_i64(json_field(&value, "PositionTicks")),
        played_to_completion: json_bool(json_field(&value, "PlayedToCompletion")),
        audio_stream_index: json_i32(json_field(&value, "AudioStreamIndex")),
        subtitle_stream_index: json_i32(json_field(&value, "SubtitleStreamIndex")),
        volume_level: json_i32(json_field(&value, "VolumeLevel")),
        is_muted: json_bool(json_field(&value, "IsMuted")),
        is_paused: json_bool(json_field(&value, "IsPaused")),
        play_method: json_string(json_field(&value, "PlayMethod"))
            .as_deref()
            .and_then(parse_play_method),
        live_stream_id: json_string(json_field(&value, "LiveStreamId")),
        play_session_id: json_string(json_field(&value, "PlaySessionId")),
        repeat_mode: json_string(json_field(&value, "RepeatMode"))
            .as_deref()
            .and_then(parse_repeat_mode),
        sleep_timer_mode: json_string(json_field(&value, "SleepTimerMode")),
        shuffle: json_bool(json_field(&value, "Shuffle")),
        subtitle_offset: json_i32(json_field(&value, "SubtitleOffset")),
        playback_rate: json_f64(json_field(&value, "PlaybackRate")),
        playlist_item_ids: playlist_id_slots(json_field(&value, "PlaylistItemIds")),
        playlist_index: json_i32(json_field(&value, "PlaylistIndex")),
        playlist_length: json_i32(json_field(&value, "PlaylistLength")),
        event_name: json_string(json_field(&value, "EventName"))
            .as_deref()
            .and_then(parse_progress_event),
    }
}

/// Empty bodies are legitimate query-only requests. A malformed or non-object
/// body acknowledges the client without performing any lifecycle transition.
pub(super) fn parse_playback_body(bytes: Bytes) -> Option<PlaybackProgressInfo> {
    if bytes.is_empty() {
        return Some(PlaybackProgressInfo::default());
    }
    let value = serde_json::from_slice::<Value>(&bytes).ok()?;
    value.is_object().then(|| playback_report_from_value(value))
}

pub(super) async fn get_sessions(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<SessionsQuery>,
) -> AppResult<impl IntoResponse> {
    // openapi.json: GET /Sessions 返回活跃 sessions 数组
    // Apply exact filters in SQL before assembling session DTOs.  A server
    // with many concurrent players otherwise reads every active session for a
    // targeted client-management poll.
    let mut rows = if let Some(session_id) = q.id.as_deref() {
        let session_id = canonical_session_id(session_id);
        emby_db::repo::sessions::get_active_by_id(&state.db, &session_id)
            .await?
            .into_iter()
            .collect()
    } else if let Some(device_id) = q.device_id.as_deref() {
        emby_db::repo::sessions::get_active_by_device(&state.db, device_id).await?
    } else {
        emby_db::repo::sessions::get_active(&state.db).await?
    };
    // Session details contain device and playback information. Match the
    // access rule used by WebSocket updates and remote-control endpoints
    // before converting rows (which can require related-item lookups).
    rows.retain(|row| can_access_session(&auth, row));

    if let Some(uid) = q.controllable_by_user_id.as_deref() {
        let requested_user_id = Uuid::parse_str(uid).ok();
        rows.retain(|row| {
            row.user_id
                .map(|user_id| user_id.simple().to_string())
                .as_deref()
                == Some(uid)
                || requested_user_id
                    .is_some_and(|user_id| additional_users_contains(&row.capabilities, user_id))
        });
    }
    // The SQL branch above selects the most selective exact filter. Keep the
    // second check so requests carrying both filters retain their intersection
    // semantics.
    if let Some(device_id) = q.device_id.as_deref() {
        rows.retain(|row| row.device_id == device_id);
    }
    if let Some(session_id) = q.id.as_deref() {
        let session_id = canonical_session_id(session_id);
        rows.retain(|row| canonical_session_id(&row.id) == session_id);
    }
    Ok(Json(session_rows_to_emby_json(&state, &rows).await?))
}

pub(super) async fn update_capabilities(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CapabilitiesQuery>,
) -> AppResult<impl IntoResponse> {
    let session_id = canonical_session_id(q.id.as_deref().unwrap_or(&auth.session_id));
    let runtime_lock = state.session_runtime_lock(&session_id);
    let _runtime_guard = runtime_lock.lock().await;
    let Some(_) = emby_db::repo::sessions::get_by_id(&state.db, &session_id).await? else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let row = require_session_control(&state, &auth, &session_id).await?;
    let mut caps = row.capabilities;
    let previous_caps = caps.clone();
    let root = ensure_json_object(&mut caps);
    if let Some(values) = comma_list(q.playable_media_types.as_deref()) {
        root.insert("PlayableMediaTypes".into(), json!(values));
    }
    if let Some(values) = comma_list(q.supported_commands.as_deref()) {
        root.insert("SupportedCommands".into(), json!(values));
    }
    if let Some(value) = q.supports_media_control {
        root.insert("SupportsMediaControl".into(), json!(value));
    }
    if let Some(value) = q.supports_sync {
        root.insert("SupportsSync".into(), json!(value));
    }
    if caps == previous_caps {
        return Ok(StatusCode::NO_CONTENT);
    }
    emby_db::repo::sessions::update_capabilities(&state.db, &session_id, &caps).await?;
    state.cache_session_capabilities(&session_id, caps.into());
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn update_full_capabilities(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<CapabilitiesQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let session_id = canonical_session_id(q.id.as_deref().unwrap_or(&auth.session_id));
    if emby_db::repo::sessions::get_by_id(&state.db, &session_id)
        .await?
        .is_some()
    {
        require_session_control(&state, &auth, &session_id).await?;
    }
    let body = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    update_session_capabilities_value(&state, &session_id, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_play_queue(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(q): Query<PlayQueueQuery>,
) -> AppResult<impl IntoResponse> {
    // A remote-control poll normally targets one session or one device.  Do
    // not materialize every active playback session before applying an exact
    // filter; retain the second in-memory check below for requests containing
    // both filters, whose semantics are their intersection.
    let requested_session_id = q.id.as_deref().map(canonical_session_id);
    let mut rows = if requested_session_id.is_none() && q.device_id.is_none() {
        let own_session_id = canonical_session_id(&auth.session_id);
        match emby_db::repo::sessions::get_by_id(&state.db, &own_session_id).await? {
            Some(row) => vec![row],
            None => emby_db::repo::sessions::get_active(&state.db).await?,
        }
    } else if let Some(session_id) = requested_session_id.as_deref() {
        emby_db::repo::sessions::get_active_by_id(&state.db, session_id)
            .await?
            .into_iter()
            .collect()
    } else if let Some(device_id) = q.device_id.as_deref() {
        emby_db::repo::sessions::get_active_by_device(&state.db, device_id).await?
    } else {
        unreachable!("the branches above cover every filter combination")
    };

    if let Some(session_id) = requested_session_id.as_deref() {
        rows.retain(|row| canonical_session_id(&row.id) == session_id);
    }
    if let Some(device_id) = q.device_id.as_deref() {
        rows.retain(|row| row.device_id == device_id);
    }
    rows.retain(|row| can_access_session(&auth, row));

    let queues: Vec<_> = rows.iter().map(play_queue_runtime).collect();
    let mut item_ids: Vec<i64> = queues
        .iter()
        .flat_map(|queue| queue.item_ids.iter())
        .filter_map(|item_id| parse_media_id(item_id))
        .collect();
    item_ids.sort_unstable();
    item_ids.dedup();

    let queue_items: HashMap<String, emby_db::models::MediaItemRow> =
        emby_db::repo::items::get_by_ids(&state.db, &item_ids)
            .await?
            .into_iter()
            .map(|item| (item.id.to_string(), item))
            .collect();

    let mut items = Vec::new();
    for queue in queues {
        for (index, item_id) in queue.item_ids.iter().enumerate() {
            let Some(item) = queue_items.get(item_id) else {
                continue;
            };
            let mut item_json = serde_json::to_value(row_to_dto_with_server_id(
                item.clone(),
                Some(&state.config.server_id),
            ))
            .unwrap_or_else(|_| json!({}));
            if let Some(playlist_item_id) = queue
                .playlist_item_ids
                .get(index)
                .filter(|value| !value.is_empty())
            {
                item_json["PlaylistItemId"] = json!(playlist_item_id);
            }
            items.push(item_json);
        }
    }

    let total_record_count = items.len();
    Ok(Json(json!({
        "Items": items,
        "TotalRecordCount": total_record_count,
    })))
}

pub(super) async fn send_command(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let command = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    let name = command
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("GeneralCommand")
        .to_string();
    let arguments = command
        .get("Arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    broadcast_general_command(&state, &id, auth.user_id, &name, arguments);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn send_named_command(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, command)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    send_control_general_command(&state, &id, auth.user_id, &command);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn instruct_play(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<PlayInstructionQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let mut command = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    let root = ensure_json_object(&mut command);
    if let Some(item_ids) = comma_list(q.item_ids.as_deref()) {
        root.insert("ItemIds".into(), json!(item_ids));
    }
    if let Some(position) = q.start_position_ticks {
        root.insert("StartPositionTicks".into(), json!(position));
    }
    if let Some(play_command) = q.play_command.as_deref() {
        root.insert("PlayCommand".into(), json!(play_command));
    }
    normalize_control_command_ids(&mut command);
    send_play_command(&state, &id, auth.user_id, command);
    Ok(StatusCode::NO_CONTENT)
}

fn parse_optional_json_object(body: Bytes) -> AppResult<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(&body)
        .map_err(|err| AppError::ValidationError(format!("Invalid JSON body: {err}")))
}

pub(super) async fn playstate_command(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, command)): Path<(String, String)>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let body = parse_optional_json_object(body)?;
    send_playstate_command(&state, &id, auth.user_id, &command, body);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn send_message(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(query): Query<MessageQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let body = parse_optional_json_object(body)?;
    let header = query
        .header
        .as_deref()
        .or_else(|| body.get("Header").and_then(Value::as_str))
        .unwrap_or("");
    let text = query
        .text
        .as_deref()
        .or_else(|| body.get("Text").and_then(Value::as_str))
        .unwrap_or("");
    let timeout_ms = query
        .timeout_ms
        .or_else(|| body.get("TimeoutMs").and_then(Value::as_i64))
        .unwrap_or(5000);
    let command = json!({
        "Header": header,
        "Text": text,
        "TimeoutMs": timeout_ms.to_string(),
    });
    send_direct_general_command(&state, &id, "DisplayMessage", command);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct MessageQuery {
    pub(super) header: Option<String>,
    pub(super) text: Option<String>,
    pub(super) timeout_ms: Option<i64>,
}

pub(super) async fn instruct_viewing(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<ViewingQuery>,
    body: Option<Json<Value>>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let mut command = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    let root = ensure_json_object(&mut command);
    if let Some(item_type) = q.item_type.as_deref() {
        root.insert("ItemType".into(), json!(item_type));
    }
    if let Some(item_id) = q.item_id.as_deref() {
        root.insert("ItemId".into(), json!(item_id));
    }
    if let Some(item_name) = q.item_name.as_deref() {
        root.insert("ItemName".into(), json!(item_name));
    }
    normalize_control_command_ids(&mut command);
    send_direct_general_command(&state, &id, "DisplayContent", command);
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn add_session_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, user_id)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    let row = require_session_control(&state, &auth, &id).await?;
    let user_id =
        Uuid::parse_str(&user_id).map_err(|_| AppError::NotFound("User not found".into()))?;
    let Some(user) = emby_db::repo::users::get_by_id(&state.db, user_id).await? else {
        return Err(AppError::NotFound("User not found".into()));
    };
    if row.user_id.is_none() || row.user_id == Some(user_id) {
        return Ok(StatusCode::NO_CONTENT);
    }
    let user_id_string = user.id.simple().to_string();
    let user_name = user.name.clone();
    let user_internal_id = stable_numeric_id(&user_id_string);
    let _ = update_session_runtime_state(&state, &id, |session_state| {
        let mut users = session_state
            .get(ADDITIONAL_USERS_STATE_KEY)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        users.retain(|entry| {
            entry.get("UserId").and_then(Value::as_str) != Some(user_id_string.as_str())
        });
        users.push(json!({
            "UserId": user_id_string,
            "UserName": user_name,
            "UserInternalId": user_internal_id,
        }));
        session_state.insert(ADDITIONAL_USERS_STATE_KEY.into(), json!(users));
    })
    .await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn remove_session_user(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, user_id)): Path<(String, String)>,
) -> AppResult<impl IntoResponse> {
    let id = canonical_session_id(&id);
    require_session_control(&state, &auth, &id).await?;
    let user_id =
        Uuid::parse_str(&user_id).map_err(|_| AppError::NotFound("User not found".into()))?;
    let _ = update_session_runtime_state(&state, &id, |session_state| {
        let mut users = session_state
            .get(ADDITIONAL_USERS_STATE_KEY)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        users.retain(|entry| {
            entry
                .get("UserId")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                != Some(user_id)
        });
        session_state.insert(ADDITIONAL_USERS_STATE_KEY.into(), json!(users));
    })
    .await?;
    state.invalidate_active_sessions_snapshot();
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod session_id_canonicalization_tests {
    use super::canonical_session_id;

    #[test]
    fn canonical_session_id_normalizes_hyphenated_uuids_and_preserves_custom_ids() {
        assert_eq!(
            canonical_session_id("550e8400-e29b-41d4-a716-446655440000"),
            "550e8400e29b41d4a716446655440000"
        );
        assert_eq!(
            canonical_session_id("550E8400-E29B-41D4-A716-446655440000"),
            "550e8400e29b41d4a716446655440000"
        );
        assert_eq!(
            canonical_session_id("0123456789abcdef0123456789abcdef:apple-tv"),
            "0123456789abcdef0123456789abcdef:apple-tv"
        );
    }
}
