use super::*;

async fn persist_reported_track_fingerprint(
    state: &emby_core::state::AppState,
    user_id: uuid::Uuid,
    item_id: i64,
    series_id: Option<i64>,
    track_type: &str,
    fingerprint: &TrackFingerprint,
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

pub async fn persist_track_selections(
    state: &emby_core::state::AppState,
    user_id: uuid::Uuid,
    item_id: i64,
    series_id: Option<i64>,
    streams: &[MediaStream],
    media_path: Option<&str>,
    selections: SelectedTracks,
) {
    for (index, kind, label) in [
        (selections.audio_index, MediaStreamType::Audio, "audio"),
        (
            selections.subtitle_index,
            MediaStreamType::Subtitle,
            "subtitle",
        ),
    ] {
        let Some(index) = index else { continue };
        let fingerprint = if kind == MediaStreamType::Subtitle && index < 0 {
            TrackFingerprint::disabled()
        } else if let Some(stream) = streams
            .iter()
            .find(|s| s.index == index && s.stream_type.as_ref() == Some(&kind))
        {
            TrackFingerprint::from_stream(stream, media_path)
        } else {
            continue;
        };
        persist_reported_track_fingerprint(state, user_id, item_id, series_id, label, &fingerprint)
            .await;
    }
}
