//! Shared media item rendering for catalog responses and webhook payloads.

use emby_dto::{
    base_item::{BaseItemDto, BaseItemPerson},
    enums::{ExtendedVideoTypes, LocationType, MediaProtocol, MediaSourceType, MediaStreamType},
    media_source::{MediaSourceInfo, MediaStream, NameLongIdPair},
};
use serde_json::Value;
use std::path::Path;

use crate::types::{emby_date, stable_tag};

pub fn decode_jsonb_or_default<T>(item_id: i64, field: &str, value: Value) -> T
where
    T: serde::de::DeserializeOwned + Default,
{
    if value.is_null() {
        return T::default();
    }
    serde_json::from_value(value).unwrap_or_else(|error| {
        tracing::warn!(%item_id, field, %error, "Corrupt JSONB column; falling back to default");
        T::default()
    })
}

fn extra_string(extra: &Value, key: &str) -> Option<String> {
    extra.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn trimmed_extra_string(extra: &Value, key: &str) -> Option<String> {
    extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn extra_or_default<T: serde::de::DeserializeOwned + Default>(extra: &Value, key: &str) -> T {
    extra
        .get(key)
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

pub fn row_to_dto(row: emby_db::models::MediaItemRow) -> BaseItemDto {
    row_to_dto_with_server_id(row, None)
}

pub fn row_to_dto_with_server_id(
    row: emby_db::models::MediaItemRow,
    server_id: Option<&str>,
) -> BaseItemDto {
    let row_id = row.id;
    let id = row.id.to_string();
    let item_type = row.r#type.clone();
    let presentation_unique_key =
        movie_entity_unique_key(&id, row.entity_id, &item_type, server_id);
    let parent_id = row
        .parent_id
        .or_else(|| (is_video_like(&item_type) || item_type == "Series").then_some(row.library_id));
    let MediaDescription {
        media_streams,
        media_sources,
        chapters,
        is_strm_item,
        strm_has_target_info,
    } = media_description(&row);
    let real_frame_rate = media_streams
        .iter()
        .find(|stream| stream.stream_type == Some(MediaStreamType::Video))
        .and_then(|stream| stream.real_frame_rate);
    let people = normalize_people_for_item(
        &item_type,
        decode_jsonb_or_default(row_id, "people", row.people.clone()),
    );
    let has_subtitles = media_streams
        .iter()
        .any(|s| s.stream_type == Some(MediaStreamType::Subtitle));
    let media_source_count = if media_sources.is_empty() {
        None
    } else {
        Some(media_sources.len() as i32)
    };
    let image_tags: std::collections::HashMap<String, String> =
        decode_jsonb_or_default(row_id, "image_tags", row.image_tags);
    let primary_image_tag = image_tags.get("Primary").cloned();
    let has_primary_image = primary_image_tag.is_some();
    let backdrop_image_tags: Vec<String> =
        decode_jsonb_or_default(row_id, "backdrop_image_tags", row.backdrop_image_tags);
    let extra = &row.extra_data;
    let series_name = extra_string(extra, "SeriesName");
    let season_name = if item_type == "Season" {
        Some(row.name.clone())
    } else {
        extra_string(extra, "SeasonName")
    };
    let status = extra_string(extra, "Status");
    let critic_rating = extra.get("CriticRating").and_then(|value| {
        value.as_f64().map(|number| number as f32).or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f32>().ok())
        })
    });
    let air_time = trimmed_extra_string(extra, "AirTime");
    let air_days: Vec<emby_dto::enums::DayOfWeek> = extra_or_default(extra, "AirDays");
    let forced_sort_name =
        trimmed_extra_string(extra, "ForcedSortName").or_else(|| row.sort_name.clone());
    let lock_data = row.is_locked
        || extra
            .get("LockData")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let series_primary_image_tag = extra_string(extra, "SeriesPrimaryImageTag");
    let series_primary_image_item_id = extra_string(extra, "SeriesPrimaryImageItemId");
    let parent_backdrop_item_id = extra_string(extra, "ParentBackdropItemId");
    let parent_logo_item_id = extra_string(extra, "ParentLogoItemId");
    let parent_logo_image_tag = extra_string(extra, "ParentLogoImageTag");
    let parent_thumb_item_id = extra_string(extra, "ParentThumbItemId");
    let parent_thumb_image_tag = extra_string(extra, "ParentThumbImageTag");
    let (parent_thumb_item_id, parent_thumb_image_tag) = canonical_parent_thumb(
        parent_thumb_item_id,
        parent_thumb_image_tag,
        series_primary_image_tag.as_deref(),
    );
    let parent_backdrop_image_tags: Vec<String> =
        extra_or_default(extra, "ParentBackdropImageTags");
    let production_locations: Vec<String> = extra_or_default(extra, "ProductionLocations");
    let file_name = row.path.as_deref().and_then(|p| {
        std::path::Path::new(p)
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
    });
    let bitrate = media_sources
        .iter()
        .filter_map(|s| s.bitrate)
        .max()
        .or_else(|| {
            let sum: i32 = media_streams.iter().filter_map(|s| s.bit_rate).sum();
            (sum > 0).then_some(sum)
        });
    let is_video_item = video_item_media_type(&item_type).is_some();
    let primary_image_aspect_ratio = if item_type == "Episode" {
        match (row.width, row.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some(width as f64 / height as f64)
            }
            _ if has_primary_image => Some(16.0 / 9.0),
            _ => None,
        }
    } else if has_primary_image {
        Some(2.0 / 3.0)
    } else {
        match (row.width, row.height) {
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some(width as f64 / height as f64)
            }
            _ => None,
        }
    };
    let normalized_container = normalize_container_name(row.container.as_deref());
    let mime_type = if is_video_item && (!is_strm_item || strm_has_target_info) {
        media_sources
            .first()
            .and_then(|source| source.mime_type.clone())
            .or_else(|| {
                media_mime_type(normalized_container.as_deref(), row.path.as_deref())
                    .map(str::to_string)
            })
    } else {
        None
    };
    let canonical_run_time_ticks = row
        .media_source_run_time_ticks
        .or_else(|| {
            media_sources
                .iter()
                .find_map(|source| source.run_time_ticks)
        })
        .or(row.run_time_ticks);
    let size = if is_strm_item && !strm_has_target_info {
        Some(0)
    } else {
        row.size
    };
    let run_time_ticks = if is_strm_item && !strm_has_target_info {
        None
    } else {
        canonical_run_time_ticks
    };
    let studios = name_long_id_pairs_from_json(&row.studios, "studio");
    let genre_items = name_long_id_pairs_from_json(&row.genres, "genre");
    let tag_items = name_long_id_pairs_from_json(&row.tags, "tag");
    let guid = row
        .guid
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    BaseItemDto {
        id: Some(id.clone()),
        guid,
        server_id: server_id.map(str::to_string),
        name: Some(row.name),
        original_title: row.original_title,
        video_codec: row.video_codec,
        audio_codec: row.audio_codec,
        average_frame_rate: row.average_frame_rate,
        real_frame_rate,
        sort_name: row.sort_name,
        forced_sort_name,
        item_type: Some(item_type.clone()),
        etag: Some(stable_tag(&format!("{id}:{:?}", row.date_modified))),
        parent_id: parent_id.map(|id| id.to_string()),
        series_id: row.series_id.map(|id| id.to_string()),
        season_id: row.season_id.map(|id| id.to_string()),
        series_name,
        season_name,
        index_number: row.index_number,
        parent_index_number: row.parent_index_number,
        production_year: row.production_year,
        community_rating: row.community_rating,
        critic_rating,
        official_rating: row.official_rating,
        production_locations,
        overview: row.overview,
        run_time_ticks,
        is_folder: Some(row.is_folder),
        path: row.path,
        container: normalized_container,
        mime_type,
        size,
        bitrate,
        file_name,
        width: row.width,
        height: row.height,
        provider_ids: serde_json::from_value(row.provider_ids).ok(),
        primary_image_tag: primary_image_tag.clone(),
        primary_image_item_id: if has_primary_image {
            Some(id.clone())
        } else {
            None
        },
        image_tags,
        backdrop_image_tags,
        primary_image_aspect_ratio,
        date_modified: row.date_modified.map(emby_date),
        parent_primary_image_item_id: if has_primary_image {
            Some(id.clone())
        } else {
            series_primary_image_item_id.clone()
        },
        parent_primary_image_tag: primary_image_tag.or_else(|| series_primary_image_tag.clone()),
        parent_logo_item_id: parent_logo_image_tag
            .as_ref()
            .and_then(|_| parent_logo_item_id.or_else(|| series_primary_image_item_id.clone())),
        parent_logo_image_tag,
        parent_backdrop_item_id,
        parent_backdrop_image_tags,
        parent_thumb_item_id,
        parent_thumb_image_tag,
        genres: decode_jsonb_or_default(row_id, "genres", row.genres),
        genre_items,
        studios,
        tags: decode_jsonb_or_default(row_id, "tags", row.tags),
        tag_items,
        taglines: row
            .tagline
            .into_iter()
            .filter(|value| !value.trim().is_empty())
            .collect(),
        external_urls: decode_jsonb_or_default(row_id, "external_urls", row.external_urls),
        remote_trailers: decode_jsonb_or_default(row_id, "remote_trailers", row.remote_trailers),
        locked_fields: decode_jsonb_or_default(row_id, "locked_fields", row.locked_fields),
        people,
        chapters,
        media_streams,
        media_sources,
        date_created: Some(emby_date(row.date_created)),
        premiere_date: row.premiere_date.map(emby_date),
        end_date: row.end_date.map(emby_date),
        status,
        air_time,
        air_days,
        can_delete: Some(matches!(
            item_type.as_str(),
            "Movie" | "Episode" | "Video" | "Trailer" | "Series" | "Season"
        )),
        can_download: Some(matches!(
            item_type.as_str(),
            "Movie" | "Episode" | "Video" | "Trailer"
        )),
        local_trailer_count: Some(0),
        part_count: if is_video_item { Some(1) } else { None },
        lock_data: Some(lock_data),
        enable_media_source_display: Some(true),
        has_subtitles: Some(has_subtitles),
        is_hd: is_emby_hd_width(row.width),
        display_preferences_id: Some(id.clone()),
        presentation_unique_key: Some(presentation_unique_key),
        display_order: (item_type == "Series").then(|| "Aired".into()),
        supports_sync: Some(true),
        media_source_count,
        media_type: video_item_media_type(&item_type).map(String::from),
        series_primary_image_tag,
        location_type: Some(LocationType::FileSystem),
        play_access: Some("Full".into()),
        video_type: video_item_media_type(&item_type).map(|_| "VideoFile".into()),
        ..Default::default()
    }
}

/// Movie versions identified as one canonical work share Emby's presentation
/// key even when their physical files live in different directories.
pub fn movie_entity_unique_key(
    item_id: &str,
    entity_id: i64,
    item_type: &str,
    server_id: Option<&str>,
) -> String {
    if item_type != "Movie" {
        return item_id.to_string();
    }

    let server_id = server_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| id.replace('-', ""));

    match server_id {
        Some(server_id) => format!("p-linlang-Movie-{entity_id}-{server_id}"),
        None => format!("p-linlang-Movie-{entity_id}"),
    }
}

/// Emby uses the encoded video width for the `IsHD` projection and filter.
/// A portrait 1080x1920 file is therefore SD for this purpose, while a
/// 1280x544 file is HD.
pub fn is_emby_hd_width(width: Option<i32>) -> Option<bool> {
    width.map(|value| value >= 1280)
}

pub fn canonical_parent_thumb(
    item_id: Option<String>,
    image_tag: Option<String>,
    series_primary_image_tag: Option<&str>,
) -> (Option<String>, Option<String>) {
    if image_tag.as_deref() == series_primary_image_tag {
        (None, None)
    } else {
        (item_id, image_tag)
    }
}

pub fn normalize_media_streams(mut streams: Vec<MediaStream>) -> Vec<MediaStream> {
    for stream in &mut streams {
        let stream_type = stream
            .stream_type
            .clone()
            .unwrap_or(MediaStreamType::Unknown);
        stream.protocol.get_or_insert(MediaProtocol::File);

        if stream.display_language.is_none() {
            stream.display_language = stream.language.as_deref().map(display_language);
        }

        if stream.display_title.is_none() {
            stream.display_title = Some(match stream_type {
                MediaStreamType::Video => build_video_display_title(stream),
                MediaStreamType::Audio => build_audio_display_title(stream),
                MediaStreamType::Subtitle => build_subtitle_display_title(stream),
                _ => stream
                    .codec
                    .clone()
                    .or_else(|| stream.title.clone())
                    .unwrap_or_else(|| "Unknown".into()),
            });
        }

        if stream_type == MediaStreamType::Subtitle {
            let codec = stream.codec.as_deref().unwrap_or_default().to_lowercase();
            stream.is_text_subtitle_stream |= matches!(
                codec.as_str(),
                "srt" | "subrip" | "ass" | "ssa" | "vtt" | "webvtt" | "ttml"
            );
            stream.supports_external_stream |= stream.is_external;
        }
    }
    streams
}

struct MediaDescription {
    media_streams: Vec<MediaStream>,
    media_sources: Vec<MediaSourceInfo>,
    chapters: Vec<emby_dto::media_source::ChapterInfo>,
    is_strm_item: bool,
    strm_has_target_info: bool,
}

pub fn row_to_media_sources(row: &emby_db::models::MediaItemRow) -> Vec<MediaSourceInfo> {
    media_description(row).media_sources
}

fn media_description(row: &emby_db::models::MediaItemRow) -> MediaDescription {
    let is_strm_item = is_strm_item_row(row);
    let stored_streams: Vec<MediaStream> =
        decode_jsonb_or_default(row.id, "media_streams", row.media_streams.clone());
    let stored_sources: Vec<MediaSourceInfo> =
        decode_jsonb_or_default(row.id, "media_sources", row.media_sources.clone());
    let strm_has_target_info =
        is_strm_item && strm_item_has_target_media_info(row, &stored_sources, &stored_streams);
    let media_streams = if is_strm_item && !strm_has_target_info {
        Vec::new()
    } else {
        normalize_media_streams(stored_streams)
    };
    let chapters = normalized_chapters_for_item(row.id, &row.chapters);
    let media_sources = normalize_sources(
        stored_sources,
        row,
        &media_streams,
        None,
        None,
        &chapters,
        is_strm_item,
        strm_has_target_info,
    );
    MediaDescription {
        media_streams,
        media_sources,
        chapters,
        is_strm_item,
        strm_has_target_info,
    }
}

pub fn normalize_media_sources(
    sources: Vec<MediaSourceInfo>,
    row: &emby_db::models::MediaItemRow,
    streams: &[MediaStream],
    direct_stream_url: Option<String>,
    transcoding_url: Option<String>,
) -> Vec<MediaSourceInfo> {
    let is_strm_item = is_strm_item_row(row);
    let strm_has_target_info =
        is_strm_item && strm_item_has_target_media_info(row, &sources, streams);
    normalize_sources(
        sources,
        row,
        streams,
        direct_stream_url,
        transcoding_url,
        &normalized_chapters_for_item(row.id, &row.chapters),
        is_strm_item,
        strm_has_target_info,
    )
}

#[allow(clippy::too_many_arguments)]
fn normalize_sources(
    mut sources: Vec<MediaSourceInfo>,
    row: &emby_db::models::MediaItemRow,
    streams: &[MediaStream],
    direct_stream_url: Option<String>,
    transcoding_url: Option<String>,
    chapters: &[emby_dto::media_source::ChapterInfo],
    is_strm_item: bool,
    strm_has_target_info: bool,
) -> Vec<MediaSourceInfo> {
    if sources.is_empty() && video_item_media_type(&row.r#type).is_some() {
        sources.push(MediaSourceInfo::default());
    }
    let default_path = row.play_path().map(String::from);

    for (source_index, source) in sources.iter_mut().enumerate() {
        let path = source.path.clone().or_else(|| default_path.clone());
        let (protocol, is_remote) = path
            .as_deref()
            .map(media_protocol_for_path)
            .unwrap_or((MediaProtocol::File, false));
        let media_streams = if source.media_streams.is_empty() {
            streams.to_vec()
        } else {
            normalize_media_streams(std::mem::take(&mut source.media_streams))
        };

        // Emby derives the primary source ID from the item ID. Preserve an
        // explicitly stored alternate-source ID after the primary source.
        let canonical_source_id = format!("mediasource_{}", row.id);
        let raw_source_id = row.id.to_string();
        if source_index == 0
            || source.id.is_none()
            || source.id.as_deref() == Some(raw_source_id.as_str())
        {
            source.id = Some(canonical_source_id);
        }
        source.item_id = Some(row.id.to_string());
        source.path = path;
        source.protocol = Some(protocol);
        source.source_type.get_or_insert(MediaSourceType::Default);
        if is_strm_item && !strm_has_target_info {
            source.container = Some("strm".into());
            source.mime_type = None;
            source.size = Some(0);
            source.run_time_ticks = None;
            source.bitrate = None;
            source.video_type = None;
            source.default_audio_stream_index = None;
            source.default_subtitle_stream_index = None;
        } else {
            source.container = source
                .container
                .as_deref()
                .and_then(|container| normalize_container_name(Some(container)))
                .or_else(|| normalize_container_name(row.container.as_deref()));
            if source
                .mime_type
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                source.mime_type =
                    media_mime_type(source.container.as_deref(), source.path.as_deref())
                        .map(str::to_string);
            }
            source.size = source.size.or(row.size);
        }
        if is_strm_item {
            // A STRM source name is a presentation value derived from its
            // target. Regenerate it on every response so legacy rows that
            // stored a URL-escaped name cannot leak that encoding to clients.
            source.name = source.path.as_deref().and_then(display_media_source_name);
        } else if source
            .name
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            source.name = media_source_name(row, source.path.as_deref());
        }
        source.is_remote = is_remote;
        if !is_strm_item || strm_has_target_info {
            source.run_time_ticks = source.run_time_ticks.or(row.run_time_ticks);
        }
        source.supports_transcoding = true;
        source.supports_direct_stream = true;
        source.supports_direct_play = true;
        source.supports_probing = true;
        if !is_strm_item {
            source.video_type.get_or_insert_with(|| "VideoFile".into());
        } else {
            source.video_type = None;
        }
        source.media_streams = if is_strm_item && !strm_has_target_info {
            Vec::new()
        } else {
            media_streams
        };
        if source.chapters.is_empty() {
            source.chapters = chapters.to_vec();
        }
        source.add_api_key_to_direct_stream_url.get_or_insert(false);
        source.has_mixed_protocols.get_or_insert(false);
        if !is_strm_item || strm_has_target_info {
            source.bitrate = source
                .bitrate
                .or_else(|| source.media_streams.iter().filter_map(|s| s.bit_rate).max());
            source.default_audio_stream_index = source.default_audio_stream_index.or_else(|| {
                source
                    .media_streams
                    .iter()
                    .find(|s| s.stream_type == Some(MediaStreamType::Audio) && s.is_default)
                    .or_else(|| {
                        source
                            .media_streams
                            .iter()
                            .find(|s| s.stream_type == Some(MediaStreamType::Audio))
                    })
                    .map(|s| s.index)
            });
            if !is_strm_item {
                source.default_subtitle_stream_index =
                    source.default_subtitle_stream_index.or_else(|| {
                        source
                            .media_streams
                            .iter()
                            .find(|s| {
                                s.stream_type == Some(MediaStreamType::Subtitle) && s.is_default
                            })
                            .map(|s| s.index)
                    });
            } else {
                source.default_subtitle_stream_index = None;
            }
        } else if is_strm_item {
            source.default_subtitle_stream_index = None;
        }
        source.direct_stream_url = source
            .direct_stream_url
            .clone()
            .or_else(|| direct_stream_url.clone());
        source.transcoding_url = source
            .transcoding_url
            .clone()
            .or_else(|| transcoding_url.clone());
    }

    sources
}

fn normalized_chapters_for_item(
    item_id: i64,
    value: &Value,
) -> Vec<emby_dto::media_source::ChapterInfo> {
    let mut chapters: Vec<emby_dto::media_source::ChapterInfo> =
        decode_jsonb_or_default(item_id, "chapters", value.clone());
    for (index, chapter) in chapters.iter_mut().enumerate() {
        chapter.chapter_index.get_or_insert(index as i32);
    }
    chapters
}

pub fn media_protocol_for_path(path: &str) -> (MediaProtocol, bool) {
    if let Some(protocol) = emby_media::strm::remote_media_protocol(path) {
        return (protocol, true);
    }
    match path.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("ftp") => (MediaProtocol::Ftp, true),
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("mms") => (MediaProtocol::Mms, true),
        _ => (MediaProtocol::File, false),
    }
}

fn video_item_media_type(item_type: &str) -> Option<&'static str> {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer").then_some("Video")
}

fn container_from_path(path: &str) -> Option<String> {
    let without_query = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_end_matches('/');
    std::path::Path::new(without_query)
        .extension()
        .and_then(|v| v.to_str())
        .and_then(|v| normalize_container_name(Some(v)))
}

fn strm_playback_container(
    stored_sources: &[MediaSourceInfo],
    row: &emby_db::models::MediaItemRow,
) -> Option<String> {
    stored_sources
        .iter()
        .find_map(|s| {
            s.container
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("strm"))
                .and_then(|v| normalize_container_name(Some(v)))
        })
        .or_else(|| {
            row.container
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("strm"))
                .and_then(|v| normalize_container_name(Some(v)))
        })
        .or_else(|| row.play_path().and_then(container_from_path))
}

fn normalize_strm_playback_media_sources(
    mut sources: Vec<MediaSourceInfo>,
    row: &emby_db::models::MediaItemRow,
    streams: &[MediaStream],
) -> Vec<MediaSourceInfo> {
    if sources.is_empty() {
        sources.push(MediaSourceInfo::default());
    }

    let target = row.play_path();
    let (protocol, is_remote) = target
        .map(media_protocol_for_path)
        .unwrap_or((MediaProtocol::File, false));
    let container = strm_playback_container(&sources, row);

    for source in &mut sources {
        source.id = Some(format!("mediasource_{}", row.id));
        source.item_id = Some(row.id.to_string());
        source.path = target.map(str::to_owned);
        source.protocol = Some(protocol.clone());
        source.source_type.get_or_insert(MediaSourceType::Default);
        source.container = source
            .container
            .as_deref()
            .filter(|v| !v.eq_ignore_ascii_case("strm"))
            .and_then(|v| normalize_container_name(Some(v)))
            .or_else(|| container.clone());
        source.size = source.size.or(row.size).or(Some(0));
        source.is_remote = is_remote;
        source.run_time_ticks = source.run_time_ticks.or(row.run_time_ticks);
        source.supports_direct_play = true;
        source.supports_direct_stream = true;
        source.supports_transcoding = true;
        source.supports_probing = true;
        source.video_type = None;
        // See `normalize_media_sources`: STRM source names are derived values,
        // not persisted user labels. This also corrects URL-escaped legacy
        // source names for every PlaybackInfo response.
        source.name = target.and_then(display_media_source_name);

        let source_streams = if source.media_streams.is_empty() {
            streams.to_vec()
        } else {
            normalize_media_streams(std::mem::take(&mut source.media_streams))
        };
        source.media_streams = source_streams;
        source.bitrate = source
            .bitrate
            .or_else(|| source.media_streams.iter().filter_map(|s| s.bit_rate).max());
        source.add_api_key_to_direct_stream_url.get_or_insert(false);
        source.has_mixed_protocols.get_or_insert(false);
    }

    sources
}

pub fn playback_media_sources_for_row(row: &emby_db::models::MediaItemRow) -> Vec<MediaSourceInfo> {
    let is_strm_item = is_strm_item_row(row);
    let stored_streams = serde_json::from_value(row.media_streams.clone()).unwrap_or_default();
    let media_streams = normalize_media_streams(stored_streams);
    let stored_sources: Vec<MediaSourceInfo> =
        serde_json::from_value(row.media_sources.clone()).unwrap_or_default();
    if is_strm_item {
        normalize_strm_playback_media_sources(stored_sources, row, &media_streams)
    } else {
        normalize_media_sources(stored_sources, row, &media_streams, None, None)
    }
}

fn is_strm_item_row(row: &emby_db::models::MediaItemRow) -> bool {
    row.path.as_deref().is_some_and(|path| {
        std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
    }) || row.strm_target().is_some()
}

fn strm_item_has_target_media_info(
    row: &emby_db::models::MediaItemRow,
    sources: &[MediaSourceInfo],
    streams: &[MediaStream],
) -> bool {
    fn has_non_strm_container(value: Option<&str>) -> bool {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some_and(|value| !value.eq_ignore_ascii_case("strm"))
    }

    row.size.is_some_and(|size| size > 0)
        || row.run_time_ticks.is_some_and(|ticks| ticks > 0)
        || row
            .media_source_run_time_ticks
            .is_some_and(|ticks| ticks > 0)
        || has_non_strm_container(row.container.as_deref())
        || !streams.is_empty()
        || sources.iter().any(|source| {
            source.size.is_some_and(|size| size > 0)
                || source.run_time_ticks.is_some_and(|ticks| ticks > 0)
                || has_non_strm_container(source.container.as_deref())
                || !source.media_streams.is_empty()
        })
}

fn normalize_container_name(container: Option<&str>) -> Option<String> {
    container.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        match s.to_ascii_lowercase().as_str() {
            "matroska" => "mkv".to_string(),
            "quicktime" | "mov,mp4,m4a,3gp,3g2,mj2" => "mp4".to_string(),
            other => other.to_string(),
        }
    })
}

pub fn display_media_source_name(path: &str) -> Option<String> {
    let path_without_query = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim_end_matches('/');
    let file_component = path_without_query.rsplit('/').next()?;

    // Remote STRM targets can carry an entire original path in their final URL
    // component (for example cd2's `%2F115%2F...%2Fmovie.mkv`). Decode only the
    // display component; the stored target and playback URL must remain verbatim.
    let decoded_component = if path_without_query.contains("://") {
        urlencoding::decode(file_component)
            .map(|value| value.into_owned())
            .unwrap_or_else(|_| file_component.to_string())
    } else {
        file_component.to_string()
    };

    std::path::Path::new(&decoded_component)
        .file_stem()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

fn media_source_name(row: &emby_db::models::MediaItemRow, path: Option<&str>) -> Option<String> {
    path.and_then(display_media_source_name)
        .or_else(|| row.path.as_deref().and_then(display_media_source_name))
        .or_else(|| Some(row.name.clone()))
}

fn build_video_display_title(stream: &MediaStream) -> String {
    let mut parts = Vec::new();
    if let Some(height) = stream.height {
        parts.push(if height >= 2160 {
            "4K".into()
        } else if height >= 1080 {
            "1080p".into()
        } else if height >= 720 {
            "720p".into()
        } else {
            format!("{height}p")
        });
    }
    if matches!(stream.extended_video_type, Some(ExtendedVideoTypes::Hdr10)) {
        parts.push("HDR 10".into());
    } else if stream
        .video_range
        .as_deref()
        .map(|v| v.to_lowercase().contains("hdr"))
        .unwrap_or(false)
    {
        parts.push(stream.video_range.clone().unwrap_or_default());
    }
    if let Some(codec) = stream.codec.as_deref() {
        parts.push(codec.to_uppercase());
    }
    if parts.is_empty() {
        "Video".into()
    } else {
        parts.join(" ")
    }
}

fn build_audio_display_title(stream: &MediaStream) -> String {
    let mut title = Vec::new();
    if let Some(lang) = stream.language.as_deref() {
        title.push(display_language(lang));
    }
    // AAC-LC is the normal AAC profile.  Emby presents it as "AAC", not the
    // implementation detail "LC"; exposing only the latter makes clients
    // show a misleading "LC stereo" label.
    let profile_is_baseline_aac = stream
        .codec
        .as_deref()
        .is_some_and(|codec| codec.eq_ignore_ascii_case("aac"))
        && stream
            .profile
            .as_deref()
            .is_some_and(|profile| profile.eq_ignore_ascii_case("lc"));
    if let Some(profile) = stream
        .profile
        .as_deref()
        .filter(|value| !value.is_empty() && !profile_is_baseline_aac)
    {
        title.push(profile.to_string());
    } else if let Some(codec) = stream.codec.as_deref() {
        title.push(codec.to_uppercase());
    }
    if let Some(layout) = stream.channel_layout.as_deref() {
        title.push(layout.to_string());
    } else if let Some(channels) = stream.channels {
        title.push(match channels {
            1 => "mono".into(),
            2 => "stereo".into(),
            n => format!("{n} ch"),
        });
    }
    if stream.is_default {
        title.push("(默认)".into());
    }
    if title.is_empty() {
        "Audio".into()
    } else {
        title.join(" ")
    }
}

fn build_subtitle_display_title(stream: &MediaStream) -> String {
    let mut title = Vec::new();
    if let Some(lang) = stream.language.as_deref() {
        title.push(display_subtitle_language(lang, stream.title.as_deref()));
    }
    if let Some(codec) = stream.codec.as_deref() {
        let codec = codec.to_uppercase();
        if stream.is_default {
            title.push(format!("(默认 {codec})"));
        } else {
            title.push(format!("({codec})"));
        }
    } else if stream.is_default {
        title.push("(默认)".into());
    }
    if stream.is_forced {
        title.push("(强制)".into());
    }
    if title.is_empty() {
        "Subtitle".into()
    } else {
        title.join(" ")
    }
}

fn display_subtitle_language(code: &str, title: Option<&str>) -> String {
    if let Some(title) = title {
        if title.contains("简体") || title.contains("简體") {
            return "Chinese Simplified".into();
        }
        if title.contains("繁体") || title.contains("繁體") {
            return "Chinese Traditional".into();
        }
    }
    display_language(code)
}

fn display_language(code: &str) -> String {
    match code.to_lowercase().as_str() {
        "chi" | "zho" | "zh" | "chs" | "cht" | "cn" | "zh-cn" | "zh-hans" => "Chinese",
        "eng" | "en" | "en-us" | "en-gb" => "English",
        "jpn" | "ja" | "jp" => "Japanese",
        "kor" | "ko" | "kr" => "Korean",
        "fre" | "fra" | "fr" => "French",
        "ger" | "deu" | "de" => "German",
        "spa" | "es" => "Spanish",
        "ita" | "it" => "Italian",
        "und" | "" => "Undetermined",
        other => other,
    }
    .to_string()
}

fn normalize_people(people: Vec<BaseItemPerson>) -> Vec<BaseItemPerson> {
    people
        .into_iter()
        .map(|mut person| {
            normalize_person_identity(&mut person);
            person
        })
        .collect()
}

pub fn normalize_people_for_item(
    item_type: &str,
    people: Vec<BaseItemPerson>,
) -> Vec<BaseItemPerson> {
    normalize_people(people)
        .into_iter()
        .filter_map(|mut person| {
            if item_type == "Episode" {
                if person.person_type.as_deref() == Some("Actor") {
                    person.person_type = Some("GuestStar".into());
                }
                if !person_has_primary_image(&person) {
                    return None;
                }
            }
            rewrite_person_public_id(&mut person);
            person
                .id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
                .then_some(person)
        })
        .collect()
}

fn normalize_person_identity(person: &mut BaseItemPerson) {
    if person.id.as_deref().map(str::trim).unwrap_or("").is_empty()
        && let Some(name) = person
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        person.id = Some(format!("person-{}", stable_tag(name)));
    }
}

fn person_has_primary_image(person: &BaseItemPerson) -> bool {
    person
        .primary_image_tag
        .as_deref()
        .map(str::trim)
        .is_some_and(|tag| !tag.is_empty())
}

pub fn rewrite_person_public_id(person: &mut BaseItemPerson) {
    // Prefer the materialized decimal public ID. When a credit has not been
    // projected yet, never omit `Id` (strict-typed clients such as Flutter/Dart
    // cast `Id` as non-null `String`) and never emit either a synthetic number
    // that could collide with an unrelated media item or a raw provider key.
    if let Some(public_id) = public_person_id(person) {
        person.id = Some(public_id);
        return;
    }

    let fallback_seed = person
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            person
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        });

    person.id = fallback_seed.map(|seed| {
        if seed.starts_with("person-") {
            seed.to_string()
        } else {
            format!("person-{}", stable_tag(seed))
        }
    });
}

pub fn public_person_id(person: &BaseItemPerson) -> Option<String> {
    person
        .public_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned)
}

pub fn stable_numeric_id(value: &str) -> i64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash % 2_147_483_647) as i64
}

fn name_long_id_pairs_from_json(value: &Value, namespace: &str) -> Vec<NameLongIdPair> {
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            if let Some(name) = entry
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                return Some(NameLongIdPair {
                    name: Some(name.to_string()),
                    id: Some(stable_numeric_id(&format!("{namespace}:{name}"))),
                });
            }

            let object = entry.as_object()?;
            let name = object
                .get("Name")
                .or_else(|| object.get("name"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())?
                .to_string();
            // Always derive Linlang's own deterministic numeric ID from the
            // canonical name rather than echoing a foreign source server's
            // imported `Id` (which `GenreIds`/`StudioIds` cannot resolve).
            let id = stable_numeric_id(&format!("{namespace}:{name}"));
            Some(NameLongIdPair {
                name: Some(name),
                id: Some(id),
            })
        })
        .collect()
}

pub fn is_video_like(item_type: &str) -> bool {
    matches!(item_type, "Movie" | "Episode" | "Video" | "Trailer")
}

/// Canonical media container -> MIME mapping shared across streaming,
/// `MediaSourceInfo`, and `BaseItemDto`.
fn known_container_mime(container: &str) -> Option<&'static str> {
    for candidate in container.split(',') {
        let mime = match candidate
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "mp4" | "m4v" => Some("video/mp4"),
            "mkv" | "matroska" => Some("video/x-matroska"),
            "ts" | "m2ts" | "mts" | "mpegts" => Some("video/mp2t"),
            "webm" => Some("video/webm"),
            "mov" | "qt" => Some("video/quicktime"),
            "avi" => Some("video/x-msvideo"),
            "wmv" | "asf" => Some("video/x-ms-wmv"),
            "flv" => Some("video/x-flv"),
            "mpg" | "mpeg" => Some("video/mpeg"),
            "m4s" => Some("video/iso.segment"),
            "vtt" | "webvtt" => Some("text/vtt"),
            "mp3" => Some("audio/mpeg"),
            "aac" => Some("audio/aac"),
            "m4a" => Some("audio/mp4"),
            "ogg" | "oga" => Some("audio/ogg"),
            "flac" => Some("audio/flac"),
            "wav" => Some("audio/wav"),
            "m3u8" => Some("application/x-mpegURL"),
            _ => None,
        };
        if mime.is_some() {
            return mime;
        }
    }
    None
}

/// Container -> HTTP `Content-Type`, falling back to `application/octet-stream`.
pub fn container_to_mime(container: &str) -> &'static str {
    known_container_mime(container).unwrap_or("application/octet-stream")
}

/// Infer a concrete MIME type for a media source from its container or path
/// extension (ignoring `.strm` wrappers and unknown extensions).
pub fn media_mime_type(container: Option<&str>, path: Option<&str>) -> Option<&'static str> {
    if let Some(container) = container
        && !container.eq_ignore_ascii_case("strm")
        && let Some(mime) = known_container_mime(container)
    {
        return Some(mime);
    }
    let ext = path
        .and_then(|value| value.split('?').next())
        .and_then(|value| Path::new(value).extension())
        .and_then(|value| value.to_str())?;
    if ext.eq_ignore_ascii_case("strm") {
        return None;
    }
    known_container_mime(ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_fields_keep_distinct_string_and_typed_defaults() {
        let extra = serde_json::json!({
            "SeriesName": "  ",
            "ForcedSortName": "  Title  ",
            "AirTime": "  ",
            "ProductionLocations": ["London", 5]
        });
        assert_eq!(extra_string(&extra, "SeriesName").as_deref(), Some("  "));
        assert_eq!(
            trimmed_extra_string(&extra, "ForcedSortName").as_deref(),
            Some("Title")
        );
        assert_eq!(trimmed_extra_string(&extra, "AirTime"), None);
        assert!(extra_or_default::<Vec<String>>(&extra, "ProductionLocations").is_empty());
        assert!(extra_or_default::<Vec<String>>(&extra, "Missing").is_empty());
    }
}
