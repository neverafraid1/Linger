use super::*;

pub(super) fn build_subtitle_delivery_url(
    item_id: &str,
    media_source_id: &str,
    stream_index: i32,
    extension: &str,
    token: &str,
) -> String {
    let base = format!(
        "/Videos/{item_id}/{media_source_id}/Subtitles/{stream_index}/0/Stream.{extension}"
    );
    if token.is_empty() {
        base
    } else {
        format!("{base}?api_key={}", urlencoding::encode(token))
    }
}

pub(super) fn direct_stream_container(source: &MediaSourceInfo) -> &str {
    if let Some(container) = source
        .container
        .as_deref()
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("strm"))
    {
        return if container.eq_ignore_ascii_case("matroska") {
            "mkv"
        } else {
            container
        };
    }
    if let Some(ext) = source
        .path
        .as_deref()
        .and_then(|value| value.split('?').next())
        .and_then(|value| std::path::Path::new(value).extension())
        .and_then(|value| value.to_str())
        .filter(|ext| !ext.is_empty() && !ext.eq_ignore_ascii_case("strm"))
    {
        return ext;
    }
    "mkv"
}

pub(super) fn build_direct_stream_url(
    item_id: &str,
    container: &str,
    device_id: &str,
    media_source_id: &str,
    play_session_id: &str,
    token: &str,
) -> String {
    let mut params = Vec::with_capacity(4);
    if !device_id.is_empty() && device_id != "unknown" {
        params.push(format!("DeviceId={}", urlencoding::encode(device_id)));
    }
    params.push(format!(
        "MediaSourceId={}",
        urlencoding::encode(media_source_id)
    ));
    params.push(format!(
        "PlaySessionId={}",
        urlencoding::encode(play_session_id)
    ));
    if !token.is_empty() {
        params.push(format!("api_key={}", urlencoding::encode(token)));
    }
    format!(
        "/videos/{item_id}/original.{container}?{}",
        params.join("&")
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_transcoding_url(
    item_id: &str,
    device_id: &str,
    media_source_id: &str,
    play_session_id: &str,
    token: &str,
    q: &PlaybackInfoQuery,
    resolved_audio_index: Option<i32>,
    resolved_subtitle_index: Option<i32>,
    video_transcoding_allowed: bool,
    audio_transcoding_allowed: bool,
) -> String {
    let mut params = Vec::with_capacity(10);
    if !device_id.is_empty() && device_id != "unknown" {
        params.push(format!("DeviceId={}", urlencoding::encode(device_id)));
    }
    params.push(format!(
        "MediaSourceId={}",
        urlencoding::encode(media_source_id)
    ));
    params.push(format!(
        "PlaySessionId={}",
        urlencoding::encode(play_session_id)
    ));
    params.push(format!(
        "VideoCodec={}",
        if video_transcoding_allowed {
            "h264"
        } else {
            "copy"
        }
    ));
    params.push(format!(
        "AudioCodec={}",
        if audio_transcoding_allowed {
            "aac"
        } else {
            "copy"
        }
    ));
    if let Some(audio_index) = resolved_audio_index {
        params.push(format!("AudioStreamIndex={audio_index}"));
    }
    if let Some(sub_index) = resolved_subtitle_index.filter(|&index| index >= 0) {
        params.push(format!("SubtitleStreamIndex={sub_index}"));
    }
    if let Some(start_ticks) = q.start_time_ticks.filter(|&ticks| ticks > 0) {
        params.push(format!("StartTimeTicks={start_ticks}"));
    }
    if let Some(max_bitrate) = q.max_streaming_bitrate.filter(|&br| br > 0) {
        params.push(format!("VideoBitRate={max_bitrate}"));
    }
    if !token.is_empty() {
        params.push(format!("api_key={}", urlencoding::encode(token)));
    }
    format!("/Videos/{item_id}/master.m3u8?{}", params.join("&"))
}
