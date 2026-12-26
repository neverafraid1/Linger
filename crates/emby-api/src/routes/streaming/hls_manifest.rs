use super::*;

pub(super) fn build_hls_master_playlist(
    row: &emby_db::models::MediaItemRow,
    auth: &AuthenticatedUser,
    video_transcoding_enabled: bool,
    q: &StreamQuery,
) -> String {
    let bandwidth = q
        .video_bit_rate
        .map(u64::from)
        .unwrap_or_else(|| hls_bandwidth(row));
    let average_bandwidth = (bandwidth as f64 * 0.85).round() as u64;
    let (width, height) = hls_resolution(row).unwrap_or((1920, 1080));
    let frame_rate = hls_frame_rate(row).unwrap_or(24.0);
    let direct_stream_attributes = if !video_transcoding_enabled {
        hls_direct_stream_attributes(row)
    } else {
        Default::default()
    };

    let media_url = hls_media_playlist_url(q, auth, row.id);
    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={average_bandwidth}{direct_stream_attributes},RESOLUTION={width}x{height},FRAME-RATE={frame_rate:.3}\n\
         {media_url}\n"
    )
}

pub(super) fn hls_media_playlist_url(
    q: &StreamQuery,
    auth: &AuthenticatedUser,
    item_id: i64,
) -> String {
    let playback = hls_playback(q, auth, item_id);
    let mut query_parts = vec![
        format!("api_key={}", query_token(auth)),
        "SegmentContainer=ts".to_string(),
        format!(
            "PlaySessionId={}",
            urlencoding::encode(&playback.session_id)
        ),
    ];
    if let Some(value) = q.device_id.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("DeviceId={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.media_source_id.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("MediaSourceId={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.video_codec.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("VideoCodec={}", urlencoding::encode(value)));
    }
    if let Some(value) = q.audio_codec.as_deref().filter(|v| !v.is_empty()) {
        query_parts.push(format!("AudioCodec={}", urlencoding::encode(value)));
    }
    if let Some(v) = q.video_stream_index {
        query_parts.push(format!("VideoStreamIndex={v}"));
    }
    if let Some(v) = q.audio_stream_index {
        query_parts.push(format!("AudioStreamIndex={v}"));
    }
    if let Some(v) = q.subtitle_stream_index {
        query_parts.push(format!("SubtitleStreamIndex={v}"));
    }
    if let Some(v) = q.max_width {
        query_parts.push(format!("MaxWidth={v}"));
    }
    if let Some(v) = q.max_height {
        query_parts.push(format!("MaxHeight={v}"));
    }
    if let Some(v) = q.video_bit_rate {
        query_parts.push(format!("VideoBitRate={v}"));
    }
    if let Some(v) = q.audio_bit_rate {
        query_parts.push(format!("AudioBitRate={v}"));
    }
    if let Some(v) = q.audio_channels {
        query_parts.push(format!("AudioChannels={v}"));
    }
    if let Some(v) = q.audio_sample_rate {
        query_parts.push(format!("AudioSampleRate={v}"));
    }
    if let Some(v) = q.timing.start_time_ticks {
        query_parts.push(format!("StartTimeTicks={v}"));
    }
    query_parts.push(format!("VttTimestampMap={}", q.timing.hls_clock().mpegts));

    format!("main.m3u8?{}", query_parts.join("&"))
}

/// Emby advertises source codec capabilities in the HLS master only when the
/// user's policy disallows video transcoding. Clients use this to decide if
/// direct HLS is possible before requesting the media playlist.
fn hls_direct_stream_attributes(row: &emby_db::models::MediaItemRow) -> String {
    hls_direct_stream_attributes_for_streams(&row.media_streams)
}

fn streams_of_type<'a>(media_streams: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    media_streams
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |stream| {
            stream
                .get("Type")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(kind))
        })
}

pub(super) fn hls_direct_stream_attributes_for_streams(media_streams: &Value) -> String {
    let video = streams_of_type(media_streams, "Video").next();
    let audio = streams_of_type(media_streams, "Audio").next();

    let mut attributes = String::new();
    if video
        .and_then(|stream| stream.get("ColorTransfer"))
        .and_then(Value::as_str)
        .is_some_and(|transfer| transfer.eq_ignore_ascii_case("smpte2084"))
    {
        attributes.push_str(",VIDEO-RANGE=PQ");
    }
    if let (Some(video_codec), Some(audio_codec)) = (
        video.and_then(hls_video_codec),
        audio.and_then(hls_audio_codec),
    ) {
        attributes.push_str(&format!(",CODECS=\"{video_codec},{audio_codec}\""));
    }
    attributes
}

fn hls_video_codec(stream: &Value) -> Option<String> {
    let codec = stream.get("Codec")?.as_str()?.to_ascii_lowercase();
    let profile = stream.get("Profile")?.as_str()?;
    match codec.as_str() {
        "h264" | "avc" => hls_h264_codec(profile, hls_stream_level(stream)),
        "hevc" | "h265" => hls_hevc_codec(profile),
        _ => None,
    }
}

pub(super) fn hls_stream_level(stream: &Value) -> Option<i64> {
    let level = stream.get("Level")?;
    level.as_i64().or_else(|| {
        level.as_f64().and_then(|value| {
            (value.is_finite() && value.fract() == 0.0 && value >= 0.0 && value <= i64::MAX as f64)
                .then_some(value as i64)
        })
    })
}

pub(super) fn hls_h264_codec(profile: &str, level: Option<i64>) -> Option<String> {
    let profile = match profile.to_ascii_lowercase().as_str() {
        "baseline" | "constrained baseline" => "42",
        "main" => "4d",
        "extended" => "58",
        "high" => "64",
        "high 10" => "6e",
        "high 4:2:2" => "7a",
        "high 4:4:4 predictive" => "f4",
        _ => return None,
    };
    let level = u8::try_from(level?).ok()?;
    Some(format!("avc1.{profile}00{level:02x}"))
}

pub(super) fn hls_hevc_codec(profile: &str) -> Option<String> {
    match profile.to_ascii_lowercase().as_str() {
        // These strings are the profile-level identifiers emitted by Emby for
        // HLS direct-stream planning, not a direct copy of FFprobe's level.
        "main" => Some("hvc1.1.4.L126.B0".into()),
        "main 10" => Some("hvc1.2.4.L150.B0".into()),
        _ => None,
    }
}

fn hls_audio_codec(stream: &Value) -> Option<&'static str> {
    let codec = stream.get("Codec")?.as_str()?;
    let profile = stream.get("Profile")?.as_str()?;
    (codec.eq_ignore_ascii_case("aac") && profile.eq_ignore_ascii_case("LC")).then_some("mp4a.40.2")
}

fn hls_bandwidth(row: &emby_db::models::MediaItemRow) -> u64 {
    let stream_bitrate = streams_of_type(&row.media_streams, "Video")
        .find_map(|stream| stream.get("BitRate").and_then(Value::as_u64));
    stream_bitrate
        .or_else(|| {
            let size = row.size? as f64;
            let duration = row.run_time_ticks? as f64 / 10_000_000.0;
            (duration > 0.0).then(|| ((size * 8.0) / duration).round() as u64)
        })
        .unwrap_or(8_000_000)
        .max(64_000)
}

fn hls_resolution(row: &emby_db::models::MediaItemRow) -> Option<(i32, i32)> {
    match (row.width, row.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Some((width, height)),
        _ => streams_of_type(&row.media_streams, "Video").find_map(|stream| {
            let width = i32::try_from(stream.get("Width")?.as_i64()?).ok()?;
            let height = i32::try_from(stream.get("Height")?.as_i64()?).ok()?;
            (width > 0 && height > 0).then_some((width, height))
        }),
    }
}

fn hls_frame_rate(row: &emby_db::models::MediaItemRow) -> Option<f32> {
    row.average_frame_rate.filter(|fps| *fps > 0.0).or_else(|| {
        streams_of_type(&row.media_streams, "Video").find_map(|stream| {
            stream
                .get("AverageFrameRate")
                .and_then(Value::as_f64)
                .filter(|fps| *fps > 0.0)
                .map(|fps| fps as f32)
        })
    })
}

pub(super) fn rewrite_hls_playlist_urls(
    content: &str,
    token: &str,
    media_source_id: Option<&str>,
) -> String {
    let media_source_query = media_source_id
        .filter(|value| !value.is_empty())
        .map(|value| format!("&MediaSourceId={}", urlencoding::encode(value)))
        .unwrap_or_default();
    content
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains("api_key=") {
                line.to_string()
            } else if is_hls_segment_reference(trimmed) && !trimmed.contains('/') {
                format!(
                    "{}{}",
                    append_hls_api_key(&format!("hls1/main/{trimmed}"), token),
                    media_source_query
                )
            } else if trimmed.contains('?') {
                format!("{line}&api_key={token}{media_source_query}")
            } else {
                format!("{line}?api_key={token}{media_source_query}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_hls_segment_reference(line: &str) -> bool {
    let path = line.split('?').next().unwrap_or(line).to_ascii_lowercase();
    path.ends_with(".ts") || path.ends_with(".aac") || path.ends_with(".m4s")
}

fn append_hls_api_key(url: &str, token: &str) -> String {
    if url.contains('?') {
        format!("{url}&api_key={token}")
    } else {
        format!("{url}?api_key={token}")
    }
}
