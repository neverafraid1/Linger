use super::*;

pub(super) async fn build_playback_info_inner(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    item_id: i64,
    q: PlaybackInfoQuery,
) -> AppResult<Json<Value>> {
    let user_id = parse_emby_query_user_id(q.user_id.as_deref())?.unwrap_or(auth.user_id);
    if !auth.is_admin && user_id != auth.user_id {
        return Err(AppError::Forbidden(
            "Cannot request playback info for another user".into(),
        ));
    }
    let (row, permissions) = require_item_with_permissions(state, user_id, item_id).await?;
    if !permissions.allows("EnableMediaPlayback") {
        return Ok(Json(json!({
            "MediaSources": [],
            "ErrorCode": "NotAllowed",
        })));
    }
    let video_transcoding_allowed = permissions.allows("EnableVideoPlaybackTranscoding");
    let audio_transcoding_allowed = permissions.allows("EnableAudioPlaybackTranscoding");
    let remuxing_allowed = permissions.allows("EnablePlaybackRemuxing");
    let allow_direct_play = q.enable_direct_play.unwrap_or(true);
    let allow_direct_stream = q.enable_direct_stream.unwrap_or(true);
    let allow_transcoding = q.enable_transcoding.unwrap_or(true)
        && (video_transcoding_allowed || audio_transcoding_allowed || remuxing_allowed);

    let play_session_id = uuid::Uuid::new_v4().to_string();
    let mut version_rows = match row.r#type.as_str() {
        "Movie" | "Episode" => {
            emby_db::repo::items::get_by_entity_ids(&state.db, &[row.entity_id]).await?
        }
        _ => vec![row.clone()],
    };
    let checked = hydrate_strm_mediainfo_sidecars_inline(state, &mut version_rows).await;
    queue_probes(state, &version_rows, checked);
    let mut media_sources = version_rows
        .iter()
        .flat_map(playback_media_sources_for_row)
        .collect::<Vec<_>>();

    if let Some(requested_media_source_id) = q.media_source_id.as_deref() {
        if let Some(index) = media_sources
            .iter()
            .position(|source| source.id.as_deref() == Some(requested_media_source_id))
        {
            media_sources = vec![media_sources.remove(index)];
        } else if q.media_source_id_from_body {
            return Ok(Json(json!({
                "MediaSources": [],
                "ErrorCode": "NoCompatibleStream",
            })));
        }
    }

    let (enable_subtitle_extraction, global_track_prefs) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enable_subtitle_extraction,
            rt.playback_track_preferences.clone(),
        )
    };
    let (effective_prefs, remembered) =
        load_track_selection_context(state, user_id, &row, &global_track_prefs).await?;
    let source_ctx = PlaybackSourceConfigContext {
        fallback_item_id: id,
        play_session_id: &play_session_id,
        device_id: &auth.device_id,
        token: &auth.token,
        query: &q,
        enable_subtitle_extraction,
        allow_direct_play,
        allow_direct_stream,
        allow_transcoding,
        video_transcoding_allowed,
        audio_transcoding_allowed,
    };
    use emby_app::track_selection::{ClassifiedTracks, SelectedTracks, persist_track_selections};
    let remember = q.is_playback == Some(true)
        && ((q.audio_stream_index.is_some() && effective_prefs.remember_audio_selections)
            || (q.subtitle_stream_index.is_some() && effective_prefs.remember_subtitle_selections));
    let target = remember.then(|| {
        let id = row.id.to_string();
        media_sources
            .iter()
            .position(|source| {
                source
                    .item_id
                    .as_deref()
                    .unwrap_or(source_ctx.fallback_item_id)
                    == id
            })
            .unwrap_or(0)
    });
    for (index, source) in media_sources.iter_mut().enumerate() {
        let tracks = ClassifiedTracks::new(&source.media_streams, source.path.as_deref());
        let selected = tracks.select(
            &effective_prefs,
            &remembered,
            q.audio_stream_index,
            q.subtitle_stream_index,
        );
        let baseline = (target == Some(index))
            .then(|| tracks.select(&effective_prefs, &remembered, None, None));
        let allow =
            source_allows_embedded_subtitle_extraction(state, row.library_id, source, &source_ctx)
                .await;
        configure_media_source_for_playback(source, &source_ctx, allow, selected);
        if let Some(default) = baseline {
            let changed = SelectedTracks {
                audio_index: q.audio_stream_index.filter(|_| {
                    effective_prefs.remember_audio_selections
                        && selected.audio_index != default.audio_index
                }),
                subtitle_index: q.subtitle_stream_index.filter(|_| {
                    effective_prefs.remember_subtitle_selections
                        && selected.subtitle_index != default.subtitle_index
                }),
            };
            persist_track_selections(
                state,
                user_id,
                row.id,
                row.series_id,
                &source.media_streams,
                source.path.as_deref(),
                changed,
            )
            .await;
        }
    }

    let media_sources_json: Vec<Value> = media_sources
        .into_iter()
        .map(|source| {
            let mut value = serde_json::to_value(source).unwrap_or_else(|_| json!({}));
            if let Some(obj) = value.as_object_mut() {
                obj.remove("VideoType");
                obj.entry("ItemId").or_insert_with(|| json!(id));
                obj.insert("AddApiKeyToDirectStreamUrl".into(), json!(false));
                obj.insert("ReadAtNativeFramerate".into(), json!(false));
            }
            value
        })
        .collect();

    Ok(Json(json!({
        "MediaSources": media_sources_json,
        "PlaySessionId": play_session_id,
    })))
}

pub(super) struct PlaybackSourceConfigContext<'a> {
    pub(super) fallback_item_id: &'a str,
    pub(super) play_session_id: &'a str,
    pub(super) device_id: &'a str,
    pub(super) token: &'a str,
    pub(super) query: &'a PlaybackInfoQuery,
    pub(super) enable_subtitle_extraction: bool,
    pub(super) allow_direct_play: bool,
    pub(super) allow_direct_stream: bool,
    pub(super) allow_transcoding: bool,
    pub(super) video_transcoding_allowed: bool,
    pub(super) audio_transcoding_allowed: bool,
}

async fn load_track_selection_context(
    state: &ApiState,
    user_id: uuid::Uuid,
    row: &emby_db::models::MediaItemRow,
    global_track_prefs: &emby_core::state::PlaybackTrackPreferences,
) -> AppResult<(
    emby_app::track_selection::EffectiveTrackPreferences,
    emby_app::track_selection::RememberedTracks,
)> {
    let user_config = emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .map(|user| user.configuration)
        .unwrap_or_else(|| json!({}));
    let effective_prefs = emby_app::track_selection::EffectiveTrackPreferences::resolve(
        global_track_prefs,
        &user_config,
    );
    let remembered = if effective_prefs.remember_audio_selections
        || effective_prefs.remember_subtitle_selections
    {
        let remembered_rows = emby_db::repo::track_selections::get_for_playback(
            &state.db,
            user_id,
            row.id,
            row.series_id,
        )
        .await
        .unwrap_or_default();
        emby_app::track_selection::RememberedTracks::from_rows(&remembered_rows)
    } else {
        emby_app::track_selection::RememberedTracks::from_rows(&[])
    };
    Ok((effective_prefs, remembered))
}
