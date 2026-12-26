use super::*;

pub(super) async fn hls_subtitles_playlist(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(timing): Query<StreamTiming>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let segment_length = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "SubtitleSegmentLength",
    ) {
        Ok(length) => length.unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    let current_subtitle_stream_index = match crate::query::parse_emby_optional_i32_query_parameter(
        raw_query.as_deref(),
        "CurrentSubtitleStreamIndex",
    ) {
        Ok(index) => index.unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    let Some(media_source_id) =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "MediaSourceId")
            .filter(|value| !value.is_empty())
    else {
        return plain_streaming_error(OBJECT_REFERENCE_NOT_SET);
    };
    let (_, row, _) =
        match resolve_streaming_item(&state, &auth, &id, Some(media_source_id.as_str())).await {
            Ok(item) => item,
            Err(response) => return response,
        };
    let Some(source) = subtitles::match_media_source(&row.media_sources, row.id, &media_source_id)
    else {
        return plain_streaming_error(OBJECT_REFERENCE_NOT_SET);
    };
    let manifest_subtitles =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "ManifestSubtitles")
            .unwrap_or_default();
    let play_session_id =
        crate::query::parse_emby_string_query_parameter(raw_query.as_deref(), "PlaySessionId")
            .unwrap_or_default();
    let playlist = hls_subtitle_playlist(SubtitlePlaylist {
        media_source_id: &media_source_id,
        current_subtitle_stream_index,
        subtitle_segment_length: segment_length,
        runtime_ticks: selected_media_source_runtime_ticks(source).or(row.run_time_ticks),
        manifest_subtitles: &manifest_subtitles,
        play_session_id: &play_session_id,
        encoded_token: &query_token(&auth),
        clock: timing.hls_clock(),
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(playlist))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Default)]
pub(super) struct SubtitlePlaylist<'a> {
    pub(super) media_source_id: &'a str,
    pub(super) current_subtitle_stream_index: i32,
    pub(super) subtitle_segment_length: i32,
    pub(super) runtime_ticks: Option<i64>,
    pub(super) manifest_subtitles: &'a str,
    pub(super) play_session_id: &'a str,
    pub(super) encoded_token: &'a str,
    pub(super) clock: HlsClock,
}

pub(super) fn hls_subtitle_playlist(request: SubtitlePlaylist<'_>) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let SubtitlePlaylist {
        media_source_id,
        current_subtitle_stream_index,
        subtitle_segment_length,
        runtime_ticks,
        manifest_subtitles,
        play_session_id,
        encoded_token,
        clock,
    } = request;
    let start_ticks = (clock.local_ms as i64).saturating_mul(10_000);
    let runtime_ticks = runtime_ticks
        .unwrap_or_default()
        .saturating_sub(start_ticks)
        .max(0);
    let mut timing_query = format!("VttTimestampMap={}", clock.mpegts);
    if start_ticks > 0 {
        timing_query.push_str(&format!("&StartTimeTicks={start_ticks}"));
    }
    let mut playlist = String::from("#EXTM3U\n");

    if subtitle_segment_length <= 0 {
        let manifest_subtitles = if manifest_subtitles.is_empty() {
            "vtt"
        } else {
            manifest_subtitles
        };
        let duration = runtime_ticks.saturating_add(TICKS_PER_SECOND - 1) / TICKS_PER_SECOND;
        let mut direct_query = format!("AddVttTimeMap=true&{timing_query}");
        if !encoded_token.is_empty() {
            direct_query.push_str("&api_key=");
            direct_query.push_str(encoded_token);
        }
        playlist.push_str(&format!(
            "#EXT-X-TARGETDURATION:{duration}\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:{duration},\n\
             {media_source_id}/Subtitles/{current_subtitle_stream_index}/Stream.{manifest_subtitles}?{direct_query}\n\
             #EXT-X-ENDLIST\n"
        ));
        return playlist;
    }

    let segment_ticks = i64::from(subtitle_segment_length).saturating_mul(TICKS_PER_SECOND);
    playlist.push_str(&format!(
        "#EXT-X-TARGETDURATION:{subtitle_segment_length}\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n"
    ));
    // Each segment URL must be independently usable, including on a
    // different connection from the original manifest request.
    let mut segment_query = format!(
        "PlaySessionId={}&{timing_query}&CurrentSubtitleStreamIndex={current_subtitle_stream_index}&SubtitleSegmentLength={subtitle_segment_length}&MediaSourceId={}",
        urlencoding::encode(play_session_id),
        urlencoding::encode(media_source_id),
    );
    if !encoded_token.is_empty() {
        segment_query.push_str("&api_key=");
        segment_query.push_str(encoded_token);
    }
    let mut remaining_ticks = runtime_ticks;
    let mut segment_index = 0_u64;
    while remaining_ticks > 0 {
        let duration_ticks = remaining_ticks.min(segment_ticks);
        playlist.push_str(&format!(
            "#EXTINF:{},\n\
             hls1/subs/{segment_index}.vtt?{segment_query}\n",
            hls_subtitle_duration_text(duration_ticks),
        ));
        remaining_ticks -= duration_ticks;
        segment_index += 1;
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    playlist
}

pub(super) fn hls_subtitle_duration_text(ticks: i64) -> String {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    let ticks = ticks.max(0);
    let whole_seconds = ticks / TICKS_PER_SECOND;
    let fractional_ticks = ticks % TICKS_PER_SECOND;
    if fractional_ticks == 0 {
        return whole_seconds.to_string();
    }
    let fractional = format!("{fractional_ticks:07}");
    format!("{whole_seconds}.{}", fractional.trim_end_matches('0'))
}

/// HLS subtitle manifests are bound to a concrete source. A library item's
/// cached duration can predate a probe, while the selected media source holds
/// the current duration used by Emby's HLS manifest generator.
pub(super) fn selected_media_source_runtime_ticks(source: Option<&Value>) -> Option<i64> {
    source
        .and_then(|s| s.get("RunTimeTicks")?.as_i64())
        .filter(|ticks| *ticks >= 0)
}

pub(super) fn subtitle_segment_window(
    segment_file: &str,
    length: i32,
    runtime_ticks: Option<i64>,
    clock: HlsClock,
) -> Option<emby_media::subtitle::HlsSubtitleSegment> {
    let (index, extension) = split_hls_segment_file(segment_file)?;
    if !extension.eq_ignore_ascii_case("vtt") {
        return None;
    }
    emby_media::subtitle::HlsSubtitleSegment::at_clock(
        index.parse().ok()?,
        length,
        runtime_ticks?,
        clock,
    )
}

pub(super) async fn serve_hls_subtitle_segment(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    segment_file: &str,
    q: &StreamQuery,
    include_body: bool,
) -> Response {
    let Some(length) = q.subtitle_segment_length.filter(|length| *length > 0) else {
        return AppError::ValidationError("Expected a positive SubtitleSegmentLength".into())
            .into_response();
    };
    let source = q.media_source_id.as_deref();
    let (_, row, permissions) = match resolve_streaming_item(state, auth, id, source).await {
        Ok(item) => item,
        Err(response) => return response,
    };
    if let Some(response) = media_playback_denial(state, auth, &permissions).await {
        return response;
    }
    let primary = format!("mediasource_{}", row.id);
    let source =
        subtitles::selected_media_source(&row.media_sources, &primary, source.unwrap_or(&primary));
    let runtime = selected_media_source_runtime_ticks(source).or(row.run_time_ticks);
    let Some(window) = subtitle_segment_window(segment_file, length, runtime, q.timing.hls_clock())
    else {
        return missing_hls_subtitle_segment_response(include_body);
    };
    let index = q
        .current_subtitle_stream_index
        .or(q.subtitle_stream_index)
        .unwrap_or_default();
    let response = subtitles::serve_resolved_subtitle(
        state,
        &row,
        source,
        index,
        SubtitleRequest::Hls(window),
        include_body,
    )
    .await;
    if response.status() == StatusCode::NOT_FOUND {
        return missing_hls_subtitle_segment_response(include_body);
    }
    response
}
