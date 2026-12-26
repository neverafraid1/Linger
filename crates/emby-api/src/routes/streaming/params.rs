use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_transcode_params_without_item(
    state: &ApiState,
    q: &StreamQuery,
    video_codec: String,
    audio_codec: String,
    container: String,
    hls_segment_duration: Option<u32>,
    play_session_id: Option<String>,
) -> TranscodeParams {
    let encoder_settings = configured_software_encoder_settings(state, &video_codec).await;
    let hw_accel = configured_hardware_acceleration(state, &video_codec).await;
    let (start_time_secs, hls_timestamp_map) = if hls_segment_duration.is_some() {
        let clock = q.timing.hls_clock();
        (clock.start_time_secs(), Some(clock.mpegts))
    } else {
        (q.timing.start_time_secs(), None)
    };
    let mut params = TranscodeParams {
        input: String::new(),
        video_codec: Some(video_codec),
        audio_codec: Some(audio_codec),
        max_width: q.max_width,
        max_height: q.max_height,
        video_bitrate: bitrate_kbps(q.video_bit_rate),
        audio_bitrate: bitrate_kbps(q.audio_bit_rate),
        audio_channels: q.audio_channels,
        audio_sample_rate: q.audio_sample_rate,
        container,
        start_time_secs,
        hls_timestamp_map,
        video_stream_index: q.video_stream_index,
        audio_stream_index: q.audio_stream_index,
        subtitle_stream_index: q.subtitle_stream_index,
        hls_segment_duration,
        play_session_id,
        source_video_codec: None,
        hw_accel,
        ..Default::default()
    };
    if let Some(settings) = encoder_settings {
        settings.apply_to(&mut params);
    }
    params
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_transcode_params(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    input: String,
    q: &StreamQuery,
    video_codec: String,
    audio_codec: String,
    container: String,
    hls_segment_duration: Option<u32>,
    play_session_id: Option<String>,
) -> TranscodeParams {
    let mut params = build_transcode_params_without_item(
        state,
        q,
        video_codec,
        audio_codec,
        container,
        hls_segment_duration,
        play_session_id,
    )
    .await;
    params.input = input;
    params.source_video_codec = row.video_codec.clone();
    params
}

pub(super) fn infer_stream_container(
    stream_file_name: &str,
    query_container: Option<&str>,
) -> String {
    query_container
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::path::Path::new(stream_file_name)
                .extension()
                .and_then(|v| v.to_str())
        })
        .unwrap_or("mp4")
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

pub(super) fn normalize_requested_video_codec(raw: Option<&str>, default: &str) -> String {
    normalize_requested_codec(raw, default, &["copy", "h264", "hevc", "av1", "vp9", "vp8"])
}

pub(super) fn normalize_requested_audio_codec(raw: Option<&str>, default: &str) -> String {
    normalize_requested_codec(
        raw,
        default,
        &[
            "copy",
            "aac",
            "mp3",
            "libopus",
            "ac3",
            "eac3",
            "flac",
            "libvorbis",
        ],
    )
}

fn normalize_requested_codec(raw: Option<&str>, default: &str, supported: &[&str]) -> String {
    let Some(raw) = raw else {
        return default.to_string();
    };
    let mut first_valid: Option<String> = None;
    for candidate in raw.split(',') {
        let normalized = match candidate.trim().to_ascii_lowercase().as_str() {
            "" => continue,
            "avc" | "x264" => "h264".to_string(),
            "h265" | "x265" => "hevc".to_string(),
            "libmp3lame" => "mp3".to_string(),
            "opus" => "libopus".to_string(),
            "vorbis" => "libvorbis".to_string(),
            other => other.to_string(),
        };
        if supported.iter().any(|s| *s == normalized) {
            return normalized;
        }
        if first_valid.is_none() {
            first_valid = Some(normalized);
        }
    }
    first_valid.unwrap_or_else(|| default.to_string())
}
