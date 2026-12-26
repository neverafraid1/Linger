use super::*;

pub(super) fn extract_sanitized_chapters(source_item: &Value) -> Option<Value> {
    let mut chapters = source_item
        .get("Chapters")
        .filter(|value| value.is_array())?
        .clone();
    // An Emby ImagePath points into the source server's private cache.
    // Chapter artwork is copied through the image API below, so never
    // persist that inaccessible filesystem path in Linlang.
    if let Some(chapters) = chapters.as_array_mut() {
        for chapter in chapters {
            if let Some(chapter) = chapter.as_object_mut() {
                chapter.remove("ImagePath");
            }
        }
    }
    Some(chapters)
}

pub(super) struct PreparedMediaInfo {
    pub(super) sources: Value,
    pub(super) streams: Value,
    pub(super) video_codec: Option<String>,
    pub(super) audio_codec: Option<String>,
    pub(super) width: Option<i32>,
    pub(super) height: Option<i32>,
    pub(super) average_frame_rate: Option<f32>,
    pub(super) container: Option<String>,
    pub(super) size: Option<i64>,
    pub(super) run_time_ticks: Option<i64>,
}

pub(super) fn prepare_media_info(
    source_item: &Value,
    target_id: Option<i64>,
    mappings: &[PathMapping],
) -> Option<PreparedMediaInfo> {
    let mut media_sources = source_item
        .get("MediaSources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if imported_media_info_is_incomplete(source_item, &media_sources) {
        return None;
    }
    for (index, media_source) in media_sources.iter_mut().enumerate() {
        let Some(object) = media_source.as_object_mut() else {
            continue;
        };
        if let Some(path) = object.get("Path").and_then(Value::as_str) {
            object.insert("Path".into(), json!(remap_path(path, mappings)));
        }
        if let Some(target_id) = target_id {
            object.insert(
                "Id".into(),
                json!(if index == 0 {
                    format!("mediasource_{target_id}")
                } else {
                    format!("mediasource_{target_id}_{index}")
                }),
            );
            object.insert("ItemId".into(), json!(target_id.to_string()));
        }
        object.remove("DirectStreamUrl");
        object.remove("TranscodingUrl");
        if let Some(streams) = object.get_mut("MediaStreams") {
            remap_media_stream_paths(streams, mappings);
        }
    }
    let top_level_streams = source_item
        .get("MediaStreams")
        .filter(|value| value.is_array());
    // Nested streams were already remapped with their source. Only raw
    // top-level streams still need path translation.
    let streams = if let Some(top) = top_level_streams.filter(|v| streams_have_audio_or_video(v)) {
        let mut streams = top.clone();
        remap_media_stream_paths(&mut streams, mappings);
        streams
    } else {
        media_sources
            .iter()
            .filter_map(|source| source.get("MediaStreams"))
            .find(|streams| streams_have_audio_or_video(streams))
            .cloned()?
    };
    let sources = Value::Array(media_sources);
    let video_stream = streams.as_array().and_then(|streams| {
        streams.iter().find(|stream| {
            string_field(stream, "Type").is_some_and(|value| value.eq_ignore_ascii_case("Video"))
        })
    });
    let audio_stream = streams.as_array().and_then(|streams| {
        streams.iter().find(|stream| {
            string_field(stream, "Type").is_some_and(|value| value.eq_ignore_ascii_case("Audio"))
        })
    });
    let first_source = sources.as_array().and_then(|values| values.first());
    Some(PreparedMediaInfo {
        video_codec: video_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        audio_codec: audio_stream
            .and_then(|value| value.get("Codec"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        width: video_stream
            .and_then(|value| i32_field(value, "Width"))
            .or_else(|| i32_field(source_item, "Width")),
        height: video_stream
            .and_then(|value| i32_field(value, "Height"))
            .or_else(|| i32_field(source_item, "Height")),
        average_frame_rate: video_stream.and_then(|value| f32_field(value, "AverageFrameRate")),
        container: first_source
            .and_then(|value| value.get("Container"))
            .and_then(Value::as_str)
            .or_else(|| source_item.get("Container").and_then(Value::as_str))
            .map(str::to_owned),
        size: first_source
            .and_then(|value| i64_field(value, "Size"))
            .or_else(|| i64_field(source_item, "Size")),
        run_time_ticks: first_source
            .and_then(|value| i64_field(value, "RunTimeTicks"))
            .or_else(|| i64_field(source_item, "RunTimeTicks")),
        sources,
        streams,
    })
}

pub(super) fn media_info_for_insert(
    source_item: &Value,
    target_path: &Path,
    mappings: &[PathMapping],
) -> PreparedMediaInfo {
    let is_strm = emby_scanner::formats::is_strm_file(target_path);
    if let Some(mut info) = prepare_media_info(source_item, None, mappings) {
        if is_strm && info.container.is_none() {
            info.container = Some("strm".into());
        }
        return info;
    }

    // Only new items need placeholder media info when the source is incomplete.
    let container = if is_strm {
        Some("strm".into())
    } else {
        source_item
            .get("Container")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                target_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
            })
    };
    PreparedMediaInfo {
        sources: json!([]),
        streams: json!([]),
        video_codec: None,
        audio_codec: None,
        width: i32_field(source_item, "Width"),
        height: i32_field(source_item, "Height"),
        average_frame_rate: None,
        container,
        size: if is_strm {
            Some(0)
        } else {
            i64_field(source_item, "Size")
        },
        run_time_ticks: i64_field(source_item, "RunTimeTicks"),
    }
}

pub(super) async fn resolve_strm_target_if_applicable(target_path: &Path) -> Option<String> {
    if !emby_scanner::formats::is_strm_file(target_path) {
        return None;
    }
    let content = match emby_media::strm::read_strm_file(target_path).await {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(path = %target_path.display(), %error, "Cannot read STRM file during Emby import");
            return None;
        }
    };
    emby_media::strm::resolve_strm_target(target_path, &content).map(|src| match src {
        emby_media::strm::MediaSource::Local { path } => path.to_string_lossy().into_owned(),
        emby_media::strm::MediaSource::Remote { url } => url,
    })
}

pub(in crate::emby_migration) async fn import_media_info(
    state: &AppState,
    source_item: &Value,
    target_id: i64,
    mappings: &[PathMapping],
) -> AppResult<()> {
    let Some(info) = prepare_media_info(source_item, Some(target_id), mappings) else {
        tracing::debug!(
            item_id = %target_id,
            item_name = %string_field(source_item, "Name").unwrap_or_default(),
            "Skipping incomplete Emby media info"
        );
        return Ok(());
    };
    items::update_media_info(
        &state.db,
        target_id,
        &info.sources,
        &info.streams,
        info.video_codec.as_deref(),
        info.audio_codec.as_deref(),
        info.width,
        info.height,
        info.average_frame_rate,
        info.container.as_deref(),
        info.size,
        info.run_time_ticks,
    )
    .await
}

/// Emby can return a structurally non-empty `MediaSources` array before it has
/// probed the file. Persisting that placeholder prevents a later scan from
/// distinguishing it from real media information.
pub fn imported_media_info_is_incomplete(source_item: &Value, media_sources: &[Value]) -> bool {
    let maximum = |key: &str| {
        media_sources
            .iter()
            .filter_map(|source| i64_field(source, key))
            .chain(i64_field(source_item, key))
            .max()
            .unwrap_or(0)
    };
    let has_audio_or_video = media_sources
        .iter()
        .filter_map(|source| source.get("MediaStreams"))
        .chain(source_item.get("MediaStreams"))
        .any(streams_have_audio_or_video);
    maximum("Size") <= 0 || maximum("Bitrate") <= 0 || !has_audio_or_video
}

pub fn streams_have_audio_or_video(streams: &Value) -> bool {
    streams.as_array().into_iter().flatten().any(|stream| {
        string_field(stream, "Type")
            .is_some_and(|kind| matches!(kind.to_ascii_lowercase().as_str(), "video" | "audio"))
    })
}

pub fn remap_media_stream_paths(streams: &mut Value, mappings: &[PathMapping]) {
    for stream in streams.as_array_mut().into_iter().flatten() {
        let Some(stream) = stream.as_object_mut() else {
            continue;
        };
        if let Some(path) = stream.get("Path").and_then(Value::as_str) {
            stream.insert("Path".into(), json!(remap_path(path, mappings)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_stream_fallback_applies_root_mapping_exactly_once() {
        let item = json!({"MediaSources": [{
            "Size": 1024, "Bitrate": 256, "Path": "/movie.mkv",
            "MediaStreams": [
                {"Type":"Video"}, {"Type":"Audio"},
                {"Type":"Subtitle","Path":"/subs/a.srt","IsExternal":true}
            ]
        }]});
        let mappings = [PathMapping {
            from: "/".into(),
            to: "/mnt".into(),
        }];
        for id in [None, Some(42)] {
            let media = prepare_media_info(&item, id, &mappings).unwrap();
            assert_eq!(media.streams[2]["Path"], "/mnt/subs/a.srt");
            assert_eq!(media.streams, media.sources[0]["MediaStreams"]);
        }
    }
}
