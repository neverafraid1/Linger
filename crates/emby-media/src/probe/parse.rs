use super::*;

/// Parse a StrmAssistant `[ { "MediaSourceInfo": ... } ]`, Emby
/// `MediaSources`/`MediaSourceInfo`, or `ffprobe` JSON sidecar into a
/// normalized `ProbeResult`.
pub fn parse_mediainfo_sidecar(raw: &[u8], resolved_target: &str) -> Result<ProbeResult, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("invalid JSON: {error}"))?;

    if let Some(array) = value.as_array() {
        let first = array
            .first()
            .ok_or_else(|| "mediainfo sidecar array is empty".to_string())?;
        if let Some(inner) = first.get("MediaSourceInfo") {
            return parse_emby_media_source_sidecar(inner, resolved_target);
        }
        if first.get("MediaStreams").is_some() {
            return parse_emby_media_source_sidecar(first, resolved_target);
        }
        return Err(
            "unrecognized mediainfo array entry (expected MediaSourceInfo or MediaStreams)"
                .to_string(),
        );
    }

    let object = value
        .as_object()
        .ok_or_else(|| "mediainfo sidecar root must be a JSON object or array".to_string())?;

    if let Some(inner) = object.get("MediaSourceInfo") {
        return parse_emby_media_source_sidecar(inner, resolved_target);
    }
    if let Some(sources) = object.get("MediaSources").and_then(Value::as_array) {
        let first = sources
            .first()
            .ok_or_else(|| "MediaSources array is empty".to_string())?;
        return parse_emby_media_source_sidecar(first, resolved_target);
    }
    if object.contains_key("MediaStreams") {
        return parse_emby_media_source_sidecar(&value, resolved_target);
    }
    if object.get("streams").and_then(Value::as_array).is_some() {
        return parse_ffprobe_json_sidecar(&value, resolved_target);
    }

    Err("unrecognized mediainfo sidecar schema (expected MediaSourceInfo, MediaSources, MediaStreams, or ffprobe streams)".to_string())
}

pub(super) fn parse_emby_media_source_sidecar(
    value: &Value,
    resolved_target: &str,
) -> Result<ProbeResult, String> {
    let mut source_info: MediaSourceInfo = serde_json::from_value(value.clone())
        .map_err(|error| format!("invalid Emby MediaSourceInfo: {error}"))?;
    if !contains_av_stream(&source_info.media_streams) {
        return Err("Emby MediaSourceInfo contains no video or audio streams".to_string());
    }

    source_info.run_time_ticks = source_info.run_time_ticks.filter(|ticks| *ticks > 0);
    Ok(finalize_source(source_info, resolved_target, None))
}

pub(super) fn finalize_source(
    mut source_info: MediaSourceInfo,
    target: &str,
    remote: Option<bool>,
) -> ProbeResult {
    let protocol = crate::strm::remote_media_protocol(target).unwrap_or(MediaProtocol::File);
    source_info.id = Some(generate_source_id(target));
    source_info.path = Some(target.to_owned());
    source_info.is_remote = remote.unwrap_or(!matches!(protocol, MediaProtocol::File));
    source_info.protocol = Some(protocol);
    source_info.source_type = Some(MediaSourceType::Default);
    source_info.supports_transcoding = true;
    source_info.supports_direct_stream = true;
    source_info.supports_direct_play = true;
    source_info.supports_probing = true;
    ProbeResult { source_info }
}

fn disposition_flag(disposition: Option<&Map<String, Value>>, key: &str) -> bool {
    disposition
        .and_then(|flags| flags.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0
}

fn strict_i32_field(obj: &Map<String, Value>, key: &str) -> Option<i32> {
    i32::try_from(obj.get(key)?.as_i64()?).ok()
}

fn nonempty_str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn parse_ffprobe_json_sidecar(value: &Value, resolved_target: &str) -> Result<ProbeResult, String> {
    let raw_streams = value
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| "ffprobe sidecar missing streams array".to_string())?;
    let format = value.get("format").and_then(Value::as_object);

    let mut streams = Vec::new();

    for (fallback_idx, entry) in raw_streams.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let disposition = obj.get("disposition").and_then(Value::as_object);
        if disposition_flag(disposition, "attached_pic") {
            continue;
        }
        let stream_type = match obj.get("codec_type").and_then(Value::as_str) {
            Some("video") => MediaStreamType::Video,
            Some("audio") => MediaStreamType::Audio,
            Some("subtitle") => MediaStreamType::Subtitle,
            _ => continue,
        };
        let mut ms = MediaStream {
            index: strict_i32_field(obj, "index").unwrap_or(fallback_idx as i32),
            stream_type: Some(stream_type.clone()),
            codec: nonempty_str_field(obj, "codec_name")
                .map(|c| normalize_codec_name(c).to_string()),
            is_default: disposition_flag(disposition, "default"),
            is_forced: disposition_flag(disposition, "forced"),
            ..Default::default()
        };

        if let Some(tags) = obj.get("tags").and_then(Value::as_object) {
            ms.language = nonempty_str_field(tags, "language").map(str::to_string);
            ms.title = nonempty_str_field(tags, "title").map(str::to_string);
        }

        match stream_type {
            MediaStreamType::Video => {
                ms.width = strict_i32_field(obj, "width");
                ms.height = strict_i32_field(obj, "height");
                ms.profile = nonempty_str_field(obj, "profile").map(str::to_string);
                ms.level = strict_i32_field(obj, "level").and_then(codec_level);
                ms.bit_depth = obj
                    .get("bits_per_raw_sample")
                    .and_then(json_as_i32)
                    .filter(|depth| *depth > 0)
                    .or_else(|| {
                        obj.get("pix_fmt")
                            .and_then(Value::as_str)
                            .and_then(pixel_bit_depth)
                    });
                ms.color_transfer = obj
                    .get("color_transfer")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_primaries = obj
                    .get("color_primaries")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_space = obj
                    .get("color_space")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.color_range = obj
                    .get("color_range")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                ms.average_frame_rate = obj
                    .get("avg_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(parse_ffprobe_rate);
                ms.real_frame_rate = obj
                    .get("r_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(parse_ffprobe_rate);
                let mut stream_dovi = None;
                if let Some(side_data) = obj.get("side_data_list").and_then(Value::as_array) {
                    for entry in side_data {
                        if let Some(p) = entry
                            .get("dv_profile")
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok())
                        {
                            stream_dovi = Some(p);
                            break;
                        }
                    }
                }
                apply_video_range_classification(&mut ms, stream_dovi);
            }
            MediaStreamType::Audio => {
                ms.channels = strict_i32_field(obj, "channels");
                ms.sample_rate = obj.get("sample_rate").and_then(json_as_i32);
                ms.channel_layout = nonempty_str_field(obj, "channel_layout")
                    .map(str::to_string)
                    .or_else(|| channel_layout_label(ms.channels));
                ms.profile = nonempty_str_field(obj, "profile").map(str::to_string);
                ms.bit_rate = obj.get("bit_rate").and_then(json_as_i32);
            }
            MediaStreamType::Subtitle => {
                set_embedded_subtitle_delivery(&mut ms);
            }
            _ => {}
        }

        streams.push(ms);
    }

    if !contains_av_stream(&streams) {
        return Err("ffprobe sidecar contains no video or audio streams".to_string());
    }

    let duration_secs = format
        .and_then(|f| f.get("duration"))
        .and_then(json_as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.0);
    let run_time_ticks = duration_secs.map(|secs| (secs * 10_000_000.0).round() as i64);
    let size = format
        .and_then(|f| f.get("size"))
        .and_then(json_as_i64)
        .filter(|bytes| *bytes > 0);
    let bitrate = format
        .and_then(|f| f.get("bit_rate"))
        .and_then(json_as_i32)
        .filter(|bps| *bps > 0)
        .or_else(|| {
            let (Some(bytes), Some(secs)) = (size, duration_secs) else {
                return None;
            };
            let estimated = ((bytes as f64) * 8.0 / secs).round();
            (estimated > 0.0 && estimated <= i32::MAX as f64).then_some(estimated as i32)
        });
    let container = format
        .and_then(|f| f.get("format_name"))
        .and_then(Value::as_str)
        .and_then(|name| name.split(',').next())
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(finalize_source(
        MediaSourceInfo {
            container,
            size,
            run_time_ticks,
            bitrate,
            media_streams: streams,
            ..Default::default()
        },
        resolved_target,
        None,
    ))
}

fn parse_ffprobe_rate(raw: &str) -> Option<f32> {
    if let Some((num, den)) = raw.split_once('/') {
        let num = num.trim().parse::<f64>().ok()?;
        let den = den.trim().parse::<f64>().ok()?;
        if den > 0.0 && num > 0.0 {
            return Some((num / den) as f32);
        }
        return None;
    }
    raw.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn json_as_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn json_as_i32(value: &Value) -> Option<i32> {
    json_as_i64(value).and_then(|v| i32::try_from(v).ok())
}

fn json_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}
