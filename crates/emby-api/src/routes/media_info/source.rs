use super::*;

pub(crate) fn path_matches_enabled_direct_link(
    config: &emby_app::direct_link::DirectLinkConfig,
    library_id: Option<i64>,
    path: &str,
) -> bool {
    use emby_dto::admin::DirectLinkNetworkPolicy;

    if config.library_ids.is_empty()
        && config.path_prefixes.is_empty()
        && config.network_policy == DirectLinkNetworkPolicy::WanOnly
    {
        return false;
    }
    config.matches_scope(library_id, path, false, false)
}

pub(super) fn needs_embedded_subtitle_check(source: &MediaSourceInfo) -> bool {
    source.media_streams.iter().any(|stream| {
        stream.stream_type == Some(MediaStreamType::Subtitle)
            && !stream.is_external
            && stream.path.as_deref().is_none_or(str::is_empty)
            && !(stream.is_external_url == Some(true) && stream.delivery_url.is_some())
            && stream
                .codec
                .as_deref()
                .and_then(emby_media::subtitle::embedded_delivery_extension)
                .is_some()
    })
}

pub(super) async fn source_allows_embedded_subtitle_extraction(
    state: &ApiState,
    library_id: i64,
    source: &MediaSourceInfo,
    ctx: &PlaybackSourceConfigContext<'_>,
) -> bool {
    if !ctx.enable_subtitle_extraction || source.is_remote || !needs_embedded_subtitle_check(source)
    {
        return false;
    }
    let Some(path) = source
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return true;
    };
    if path.contains("://") {
        return false;
    }
    !is_managed_subtitle_path(state, library_id, path).await
}

pub(crate) async fn is_managed_subtitle_path(
    state: &ApiState,
    library_id: i64,
    path: &str,
) -> bool {
    path_matches_enabled_direct_link(&state.direct_link.config(), Some(library_id), path)
        || is_path_managed_by_clouddrive(state, path).await
}

pub(crate) async fn is_path_managed_by_clouddrive(state: &ApiState, path: &str) -> bool {
    state.clouddrive.is_managed_media_path(path).await
}

pub(super) fn configure_media_source_for_playback(
    source: &mut MediaSourceInfo,
    ctx: &PlaybackSourceConfigContext<'_>,
    allow_embedded_extraction: bool,
    selected: emby_app::track_selection::SelectedTracks,
) {
    let source_item_id = source
        .item_id
        .clone()
        .unwrap_or_else(|| ctx.fallback_item_id.to_string());
    source.item_id.get_or_insert_with(|| source_item_id.clone());
    let source_id = source
        .id
        .get_or_insert_with(|| format!("mediasource_{source_item_id}"))
        .clone();
    source.default_audio_stream_index = selected.audio_index;
    source.default_subtitle_stream_index = selected.subtitle_index;
    for stream in &mut source.media_streams {
        if stream.stream_type != Some(MediaStreamType::Subtitle) {
            continue;
        }
        configure_subtitle_delivery(
            stream,
            &source_item_id,
            &source_id,
            ctx.token,
            allow_embedded_extraction,
        );
    }
    let exceeds_max_bitrate = ctx
        .query
        .max_streaming_bitrate
        .filter(|&limit| limit > 0)
        .is_some_and(|limit| source.bitrate.is_some_and(|br| i64::from(br) > limit));
    source.supports_transcoding &= ctx.allow_transcoding;
    source.supports_direct_play &= ctx.allow_direct_play && !exceeds_max_bitrate;
    source.supports_direct_stream &= ctx.allow_direct_stream && !exceeds_max_bitrate;

    if source.supports_direct_stream && source.direct_stream_url.is_none() {
        source.direct_stream_url = Some(build_direct_stream_url(
            &source_item_id,
            direct_stream_container(source),
            ctx.device_id,
            &source_id,
            ctx.play_session_id,
            ctx.token,
        ));
    } else if !source.supports_direct_stream {
        source.direct_stream_url = None;
    }
    if source.supports_transcoding {
        if source.transcoding_url.is_none() {
            let transcode_subtitle_index = ctx
                .query
                .subtitle_stream_index
                .and(source.default_subtitle_stream_index);
            source.transcoding_url = Some(build_transcoding_url(
                &source_item_id,
                ctx.device_id,
                &source_id,
                ctx.play_session_id,
                ctx.token,
                ctx.query,
                source.default_audio_stream_index,
                transcode_subtitle_index,
                ctx.video_transcoding_allowed,
                ctx.audio_transcoding_allowed,
            ));
        }
        source
            .transcoding_sub_protocol
            .get_or_insert_with(|| "hls".to_string());
        source
            .transcoding_container
            .get_or_insert_with(|| "ts".to_string());
    } else {
        source.transcoding_url = None;
        source.transcoding_sub_protocol = None;
        source.transcoding_container = None;
    }
}

pub(super) fn configure_subtitle_delivery(
    stream: &mut MediaStream,
    item_id: &str,
    source_id: &str,
    token: &str,
    allow_embedded_extraction: bool,
) {
    use emby_dto::enums::SubtitleDeliveryMethod;

    if stream.is_external_url == Some(true) && stream.delivery_url.is_some() {
        return;
    }
    let has_external_path =
        stream.is_external || stream.path.as_deref().is_some_and(|path| !path.is_empty());
    if !has_external_path && !allow_embedded_extraction {
        stream.supports_external_stream = false;
        stream.delivery_url = None;
        stream.is_external_url = Some(false);
        stream.delivery_method = Some(SubtitleDeliveryMethod::Embed);
        return;
    }
    let Some(extension) = emby_media::subtitle::delivery_extension(
        stream.codec.as_deref(),
        stream.path.as_deref(),
        stream.is_external,
    ) else {
        stream.supports_external_stream = false;
        stream.delivery_url = None;
        if stream.delivery_method == Some(SubtitleDeliveryMethod::External) {
            stream.delivery_method = None;
        }
        return;
    };
    stream.supports_external_stream = true;
    stream.is_external_url = Some(false);
    stream
        .delivery_method
        .get_or_insert(SubtitleDeliveryMethod::External);
    stream.delivery_url = Some(build_subtitle_delivery_url(
        item_id,
        source_id,
        stream.index,
        extension,
        token,
    ));
}
