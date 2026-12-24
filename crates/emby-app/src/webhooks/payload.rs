//! Emby 4.10 `InternalNotificationRequest` payload builder and sanitization.

use chrono::Utc;
use emby_core::webhook::DeletedItemSummary;
use emby_dto::{base_item::BaseItemDto, enums::MediaProtocol, media_source::MediaSourceInfo};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::types::{EMBY_COMPAT_VERSION, emby_date};
use crate::webhooks::catalog::{NotificationSampleInfo, NotificationSamplePart};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationServerInfo {
    pub name: String,
    pub id: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationUserDto {
    pub name: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationSessionInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_end_point: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct NotificationPlaybackInfo {
    pub played_to_completion: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_ticks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_length: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_source: Option<MediaSourceInfo>,
}

/// Emby 4.10 `InternalNotificationRequest` wire payload.
/// All optional fields are omitted when `None` (never serialized as `null`) so
/// consumers like MoviePilot can safely chain `.get(...)` without crashing on
/// explicit `None` values.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct WebhookPayload {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub date: String,
    pub event: String,
    pub severity: String,
    pub server: NotificationServerInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<NotificationUserDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<NotificationSessionInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback_info: Option<NotificationPlaybackInfo>,
}

impl WebhookPayload {
    pub(super) fn new(
        event: &str,
        title: impl Into<String>,
        server_name: &str,
        server_id: &str,
    ) -> Self {
        Self {
            title: title.into(),
            description: None,
            url: None,
            date: emby_date(Utc::now()),
            event: event.to_owned(),
            severity: "Info".into(),
            server: server_info(server_name, server_id),
            user: None,
            item: None,
            session: None,
            playback_info: None,
        }
    }
}

pub fn server_info(server_name: &str, server_id: &str) -> NotificationServerInfo {
    NotificationServerInfo {
        name: server_name.to_string(),
        id: server_id.to_string(),
        version: EMBY_COMPAT_VERSION.to_string(),
    }
}

pub fn is_remote_url_path(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed.contains("://")
}

/// Sanitize a `MediaSourceInfo` before outbound webhook delivery so STRM
/// resolved direct cloud links, signed URLs, and sensitive HTTP headers never
/// leak to third-party endpoints.
pub fn sanitize_media_source_for_webhook(
    source: &mut MediaSourceInfo,
    local_item_path: Option<&str>,
) {
    let safe_local_path = local_item_path
        .map(str::trim)
        .filter(|path| !path.is_empty() && !is_remote_url_path(path))
        .map(str::to_string);

    if source.path.as_deref().is_some_and(is_remote_url_path) {
        source.path = safe_local_path.clone();
        if source.path.is_some() {
            source.protocol = Some(MediaProtocol::File);
            source.is_remote = false;
        }
    }
    if source
        .encoder_path
        .as_deref()
        .is_some_and(is_remote_url_path)
    {
        source.encoder_path = None;
    }
    if source.probe_path.as_deref().is_some_and(is_remote_url_path) {
        source.probe_path = None;
    }
    source.required_http_headers.clear();
    source.direct_stream_url = None;
    source.transcoding_url = None;
    source.live_stream_id = None;
    source.open_token = None;
}

/// Prepare a `BaseItemDto` for outbound webhook serialization:
/// - preserves `Item.Path` (local file or `.strm` path required by MoviePilot)
/// - strips remote STRM target URLs and temporary playback credentials from
///   `MediaSources`
/// - drops empty/null-prone optional maps cleanly
pub fn sanitize_item_for_webhook(dto: &mut BaseItemDto, raw_item_path: Option<&str>) {
    if dto.path.as_deref().is_some_and(is_remote_url_path) {
        dto.path = raw_item_path
            .map(str::trim)
            .filter(|path| !path.is_empty() && !is_remote_url_path(path))
            .map(str::to_string);
    }
    let local_path = raw_item_path.or(dto.path.as_deref());
    for source in &mut dto.media_sources {
        sanitize_media_source_for_webhook(source, local_path);
    }
    for stream in &mut dto.media_streams {
        if stream.path.as_deref().is_some_and(is_remote_url_path) {
            stream.path = None;
        }
        stream.delivery_url = None;
    }
}

/// Convert a sanitized `BaseItemDto` into a JSON object with explicit `null`
/// properties removed recursively so receivers never encounter `null` maps.
pub fn item_dto_to_webhook_value(dto: &BaseItemDto) -> Value {
    let mut value = serde_json::to_value(dto).unwrap_or_else(|_| json!({}));
    strip_null_fields(&mut value);
    value
}

fn strip_null_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for child in map.values_mut() {
                strip_null_fields(child);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_null_fields(item);
            }
        }
        _ => {}
    }
}

pub fn build_deleted_item_value(summary: &DeletedItemSummary, server_id: &str) -> Value {
    let mut map = Map::new();
    map.insert("Name".into(), Value::String(summary.name.clone()));
    map.insert("ServerId".into(), Value::String(server_id.to_string()));
    map.insert("Id".into(), Value::String(summary.id.to_string()));
    map.insert("Type".into(), Value::String(summary.item_type.clone()));
    if matches!(
        summary.item_type.as_str(),
        "Movie" | "Episode" | "Video" | "Trailer" | "MusicVideo"
    ) {
        map.insert("MediaType".into(), Value::String("Video".into()));
    }
    if let Some(path) = summary
        .path
        .as_deref()
        .filter(|p| !p.trim().is_empty() && !is_remote_url_path(p))
    {
        map.insert("Path".into(), Value::String(path.to_string()));
    }
    if let Some(series_id) = summary.series_id {
        map.insert("SeriesId".into(), Value::String(series_id.to_string()));
    }
    if let Some(season_id) = summary.season_id {
        map.insert("SeasonId".into(), Value::String(season_id.to_string()));
    }
    if let Some(series_name) = summary.series_name.as_deref().filter(|s| !s.is_empty()) {
        map.insert("SeriesName".into(), Value::String(series_name.to_string()));
    }
    if let Some(season_num) = summary.parent_index_number {
        map.insert("ParentIndexNumber".into(), json!(season_num));
    }
    if let Some(ep_num) = summary.index_number {
        map.insert("IndexNumber".into(), json!(ep_num));
    }
    if let Some(year) = summary.production_year {
        map.insert("ProductionYear".into(), json!(year));
    }
    if let Some(runtime) = summary.run_time_ticks {
        map.insert("RunTimeTicks".into(), json!(runtime));
    }
    if let Some(obj) = summary.provider_ids.as_object()
        && !obj.is_empty()
    {
        map.insert("ProviderIds".into(), Value::Object(obj.clone()));
    }
    Value::Object(map)
}

pub fn build_test_payload(server_name: &str, server_id: &str) -> WebhookPayload {
    WebhookPayload {
        description: Some("Test Notification Description".to_string()),
        ..WebhookPayload::new(
            "system.webhooktest",
            "Test Notification",
            server_name,
            server_id,
        )
    }
}

pub fn build_sample_payload(
    enable_multipart: bool,
    server_name: &str,
    server_id: &str,
) -> NotificationSampleInfo {
    let payload = WebhookPayload {
        description: Some("A computer hacker learns about the true nature of reality.".to_string()),
        user: Some(NotificationUserDto {
            name: "admin".to_string(),
            id: "00000000000000000000000000000001".to_string(),
        }),
        item: Some(json!({
            "Name": "The Matrix",
            "ServerId": server_id,
            "Id": "1024",
            "Type": "Movie",
            "MediaType": "Video",
            "Path": "/media/movies/The Matrix (1999)/The Matrix.mkv",
            "ProductionYear": 1999,
            "RunTimeTicks": 81_234_560_000_i64,
            "ProviderIds": {
                "Tmdb": "603",
                "Imdb": "tt0133093"
            }
        })),
        session: Some(NotificationSessionInfo {
            remote_end_point: Some("192.168.1.50".to_string()),
            client: Some("Emby Web".to_string()),
            device_name: Some("Chrome".to_string()),
            device_id: Some("sample-device-id".to_string()),
            application_version: Some(EMBY_COMPAT_VERSION.to_string()),
            id: Some("sample-session-id".to_string()),
        }),
        playback_info: Some(NotificationPlaybackInfo {
            played_to_completion: false,
            position_ticks: Some(0),
            playlist_index: Some(0),
            playlist_length: Some(1),
            playlist_item_id: Some("playlistItem0".to_string()),
            next_media_type: None,
            play_session_id: Some("sample-play-session".to_string()),
            media_source: None,
        }),
        ..WebhookPayload::new(
            "playback.start",
            "admin started playing The Matrix on Emby Web",
            server_name,
            server_id,
        )
    };

    let body = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string());
    if enable_multipart {
        NotificationSampleInfo {
            content_type: "multipart/form-data".to_string(),
            parts: vec![NotificationSamplePart {
                content_type: "application/json; charset=utf-8".to_string(),
                name: Some("data".to_string()),
                body,
            }],
        }
    } else {
        NotificationSampleInfo {
            content_type: "application/json; charset=utf-8".to_string(),
            parts: vec![NotificationSamplePart {
                content_type: "application/json; charset=utf-8".to_string(),
                name: None,
                body,
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_payload_omits_optional_nulls_and_uses_pascal_case() {
        let payload = build_test_payload("Linlang", "srv-1");
        let value = serde_json::to_value(&payload).unwrap();
        let obj = value.as_object().unwrap();
        assert_eq!(obj["Event"], "system.webhooktest");
        assert_eq!(obj["Title"], "Test Notification");
        assert_eq!(obj["Severity"], "Info");
        assert_eq!(obj["Server"]["Name"], "Linlang");
        assert_eq!(obj["Server"]["Id"], "srv-1");
        assert!(!obj.contains_key("User"));
        assert!(!obj.contains_key("Item"));
        assert!(!obj.contains_key("Session"));
        assert!(!obj.contains_key("PlaybackInfo"));
        assert!(!obj.contains_key("Url"));
    }

    #[test]
    fn sanitize_item_strips_remote_strm_links_and_headers_but_keeps_local_path() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        let mut dto = BaseItemDto {
            path: Some("/media/movies/Demo.strm".into()),
            media_sources: vec![MediaSourceInfo {
                id: Some("mediasource_42".into()),
                path: Some("https://cdn.example.com/signed?token=secret".into()),
                encoder_path: Some("https://cdn.example.com/enc?token=secret".into()),
                probe_path: Some("https://cdn.example.com/probe?token=secret".into()),
                required_http_headers: headers,
                direct_stream_url: Some("/Videos/42/stream?api_key=secret".into()),
                transcoding_url: Some("/Videos/42/master.m3u8?api_key=secret".into()),
                open_token: Some("open-secret".into()),
                live_stream_id: Some("live-secret".into()),
                is_remote: true,
                ..Default::default()
            }],
            ..Default::default()
        };

        sanitize_item_for_webhook(&mut dto, Some("/media/movies/Demo.strm"));
        assert_eq!(dto.path.as_deref(), Some("/media/movies/Demo.strm"));
        let source = &dto.media_sources[0];
        assert_eq!(source.path.as_deref(), Some("/media/movies/Demo.strm"));
        assert!(!source.is_remote);
        assert!(source.required_http_headers.is_empty());
        assert!(source.encoder_path.is_none());
        assert!(source.probe_path.is_none());
        assert!(source.direct_stream_url.is_none());
        assert!(source.transcoding_url.is_none());
        assert!(source.open_token.is_none());
        assert!(source.live_stream_id.is_none());
    }

    #[test]
    fn sample_payload_matches_multipart_and_json_modes() {
        let mp = build_sample_payload(true, "Linlang", "srv-1");
        assert_eq!(mp.content_type, "multipart/form-data");
        assert_eq!(mp.parts.len(), 1);
        assert_eq!(mp.parts[0].name.as_deref(), Some("data"));
        assert!(mp.parts[0].body.contains("\"Event\": \"playback.start\""));

        let raw = build_sample_payload(false, "Linlang", "srv-1");
        assert_eq!(raw.content_type, "application/json; charset=utf-8");
        assert_eq!(raw.parts.len(), 1);
        assert!(raw.parts[0].name.is_none());
    }
}
