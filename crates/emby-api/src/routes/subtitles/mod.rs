//! SubtitleService route handlers.

mod attachments;
mod cache;
mod extraction;
mod management;
mod provider;
mod timing;

use attachments::*;
use cache::*;
use extraction::*;
use management::*;
use provider::*;
use timing::*;

use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use emby_core::{
    concurrency::lock_unpoisoned,
    error::{AppError, AppResult},
    state::non_empty_config_value,
};
pub(super) use emby_media::subtitle::HlsSubtitleSegment as HlsSubtitleWindow;
use emby_media::{
    command::HlsClock,
    process::media_command,
    strm::redact_media_urls_in_text,
    subtitle::{
        IndexedSubtitleCues, SubtitleFormat, convert_file, embedded_delivery_extension,
        format_vtt_timestamp, subtitle_mime,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex as StdMutex},
    time::SystemTime,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::media_io::TempFileGuard;
use crate::middleware::auth::AuthenticatedUser;
use crate::opensubtitles::{OpenSubtitlesClient, OpenSubtitlesConfig, OpenSubtitlesSearch};
use crate::resource_ids::parse_media_id;
use crate::routes::access::{require_admin, require_item_media_source_access};
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    // build.rs scans literal .route(...) paths to canonicalize case before Axum
    // dispatch. Keep both full templates visible and bind their methods once.
    macro_rules! subtitle_aliases {
        ($($methods:expr => .route($videos:literal).route($items:literal)),+ $(,)?) => {{
            let mut router = Router::new();
            for prefix in ["/Videos", "/Items"] {
                $(
                    let path = if prefix == "/Videos" { $videos } else { $items };
                    router = router.route(path, $methods);
                )+
            }
            router
        }};
    }

    let router = subtitle_aliases! {
        get(get_subtitle_stream).head(get_subtitle_stream) =>
            .route("/Videos/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}")
            .route("/Items/{id}/{media_source_id}/Subtitles/{index}/Stream.{format}"),
        get(get_subtitle_stream_with_offset).head(get_subtitle_stream_with_offset) =>
            .route("/Videos/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}")
            .route("/Items/{id}/{media_source_id}/Subtitles/{index}/{start_ticks}/Stream.{format}"),
        post(upload_subtitle) =>
            .route("/Videos/{id}/Subtitles")
            .route("/Items/{id}/Subtitles"),
        delete(delete_subtitle) =>
            .route("/Videos/{id}/MediaSources/{media_source_id}/Subtitles/{index}")
            .route("/Items/{id}/MediaSources/{media_source_id}/Subtitles/{index}"),
        delete(delete_subtitle_by_index) =>
            .route("/Videos/{id}/Subtitles/{index}")
            .route("/Items/{id}/Subtitles/{index}"),
        post(delete_subtitle_by_index) =>
            .route("/Videos/{id}/Subtitles/{index}/Delete")
            .route("/Items/{id}/Subtitles/{index}/Delete"),
    };
    router
        .route(
            "/Videos/{id}/{media_source_id}/Attachments/{index}/Stream",
            get(get_attachment_stream),
        )
        .route(
            "/Items/{id}/RemoteSearch/Subtitles/{subtitle_id}",
            get(search_remote_subtitles).post(download_remote_subtitle),
        )
        .route(
            "/Providers/Subtitles/Subtitles/{subtitle_id}",
            get(download_provider_subtitle),
        )
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct SubtitleStreamQuery {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_position_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    end_position_ticks: Option<i64>,
    copy_timestamps: Option<bool>,
    add_vtt_time_map: Option<bool>,
    #[serde(
        alias = "vttTimestampMap",
        alias = "vtttimestampmap",
        deserialize_with = "crate::query::empty_i64_as_none"
    )]
    vtt_timestamp_map: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SubtitleWindow {
    start_ticks: Option<i64>,
    end_ticks: Option<i64>,
    copy_timestamps: bool,
    vtt_time_map_mpegts: Option<u64>,
}

pub(super) enum SubtitleRequest {
    Direct {
        format: String,
        window: SubtitleWindow,
    },
    Hls(HlsSubtitleWindow),
}

impl SubtitleRequest {
    fn format(&self) -> &str {
        match self {
            Self::Direct { format, .. } => format,
            Self::Hls(_) => "vtt",
        }
    }

    fn render_direct(
        format: String,
        window: SubtitleWindow,
        path: &str,
        data: Vec<u8>,
    ) -> AppResult<(Vec<u8>, &'static str)> {
        let data = convert_file(data, path, &format)?;
        let data = apply_subtitle_window(data, &format, window);
        let data = apply_vtt_timestamp_map(data, &format, window);
        Ok((data, subtitle_mime(&format)))
    }
}

impl SubtitleStreamQuery {
    fn window(&self, path_start_ticks: Option<i64>) -> SubtitleWindow {
        let start_ticks = self
            .start_position_ticks
            .or(self.start_time_ticks)
            .or(path_start_ticks);
        let vtt_time_map_mpegts = self.add_vtt_time_map.unwrap_or(false).then(|| {
            let start_secs = start_ticks
                .filter(|&ticks| ticks > 0)
                .map(|ticks| ticks as f64 / 10_000_000.0);
            HlsClock::new(start_secs, self.vtt_timestamp_map)
                .mpegts
                .max(0) as u64
        });
        SubtitleWindow {
            start_ticks,
            end_ticks: self.end_position_ticks,
            copy_timestamps: self.copy_timestamps.unwrap_or(false),
            vtt_time_map_mpegts,
        }
    }
}

async fn get_subtitle_stream(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index, format)): Path<(String, String, i32, String)>,
    Query(q): Query<SubtitleStreamQuery>,
) -> Response {
    serve_subtitle(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(None),
        method != Method::HEAD,
    )
    .await
}

async fn get_subtitle_stream_with_offset(
    method: Method,
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path((id, media_source_id, index, start_ticks, format)): Path<(
        String,
        String,
        i32,
        i64,
        String,
    )>,
    Query(q): Query<SubtitleStreamQuery>,
) -> Response {
    serve_subtitle(
        &state,
        auth.user_id,
        &id,
        &media_source_id,
        index,
        &format,
        q.window(Some(start_ticks)),
        method != Method::HEAD,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_subtitle(
    state: &ApiState,
    user_id: Uuid,
    id: &str,
    media_source_id: &str,
    index: i32,
    format: &str,
    window: SubtitleWindow,
    include_body: bool,
) -> Response {
    let Some(item_id) = parse_media_id(id) else {
        return (StatusCode::BAD_REQUEST, "Invalid item ID").into_response();
    };

    // Look up subtitle stream from media_streams JSONB
    let row = match require_item_media_source_access(state, user_id, item_id, Some(media_source_id))
        .await
    {
        Ok(row) => row,
        Err(e) => return e.into_response(),
    };
    let Some(source) = match_media_source(&row.media_sources, row.id, media_source_id) else {
        return empty_subtitle_response(format);
    };

    let request = SubtitleRequest::Direct {
        format: format.to_owned(),
        window,
    };
    serve_resolved_subtitle(state, &row, source, index, request, include_body).await
}

pub(super) async fn serve_resolved_subtitle(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
    source: Option<&Value>,
    index: i32,
    request: SubtitleRequest,
    include_body: bool,
) -> Response {
    let path = match resolve_subtitle_path(state, row, source, index, request.format()).await {
        Ok(path) => path,
        Err(error) => return error.into_response(),
    };
    serve_subtitle_file(&path, request, include_body).await
}

pub(super) async fn serve_subtitle_file(
    path: &str,
    request: SubtitleRequest,
    include_body: bool,
) -> Response {
    let (data, mime) = match read_subtitle_payload(path, request).await {
        Ok(payload) => payload,
        Err(AppError::IoError(error)) => {
            return subtitle_io_error_response(path, "Subtitle file not found", error);
        }
        Err(error) => return error.into_response(),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, data.len())
        .body(if include_body {
            Body::from(data)
        } else {
            Body::empty()
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) fn selected_media_source<'a>(
    media_sources: &'a Value,
    canonical_primary_id: &str,
    requested_id: &str,
) -> Option<&'a Value> {
    let sources = media_sources.as_array()?;
    sources
        .iter()
        .find(|source| source.get("Id").and_then(Value::as_str) == Some(requested_id))
        .or_else(|| {
            (requested_id == canonical_primary_id)
                .then(|| sources.first())
                .flatten()
        })
}

/// The canonical ID is valid even if no independent source JSON was persisted.
pub(super) fn match_media_source<'a>(
    sources: &'a Value,
    item_id: i64,
    requested: &str,
) -> Option<Option<&'a Value>> {
    let primary = format!("mediasource_{item_id}");
    let source = selected_media_source(sources, &primary, requested);
    (source.is_some() || requested == primary).then_some(source)
}

/// Boolean form for callers that only validate a source identifier.
pub fn media_source_id_matches(media_sources: &Value, item_id: i64, requested_id: &str) -> bool {
    match_media_source(media_sources, item_id, requested_id).is_some()
}

fn empty_subtitle_response(format: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, subtitle_mime(format))
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod media_source_tests {
    use super::media_source_id_matches;
    use serde_json::json;

    #[test]
    fn subtitle_streams_accept_primary_and_persisted_alternate_sources() {
        let sources = json!([
            { "Id": "legacy-primary" },
            { "Id": "alternate-source" }
        ]);
        assert!(media_source_id_matches(&sources, 42, "mediasource_42"));
        assert!(media_source_id_matches(&sources, 42, "alternate-source"));
        assert!(!media_source_id_matches(&sources, 42, "missing-source"));
    }
}

#[cfg(test)]
mod tests;
