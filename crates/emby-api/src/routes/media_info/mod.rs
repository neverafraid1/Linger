//! MediaInfoService + LiveStreamsService route handlers.

mod enrichment;
mod playback;
mod request;
mod source;
mod urls;

pub(crate) use enrichment::*;
use playback::*;
use request::*;
pub(crate) use source::*;
use urls::*;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Extension, Path, Query, RawQuery, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use emby_core::error::{AppError, AppResult};
use emby_dto::{
    enums::MediaStreamType,
    media_source::{MediaSourceInfo, MediaStream},
};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::media_io::media_source_for_probe;
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::routes::access::{parse_emby_query_user_id, require_item_with_permissions};
use crate::state::ApiState;
use emby_app::item_dto::playback_media_sources_for_row;
use emby_media::probe::media_info_facts_are_complete;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/LiveStreams/Open", post(open_live_stream))
        .route("/LiveStreams/Close", post(live_stream_noop))
        .route("/LiveStreams/MediaInfo", post(live_stream_noop))
        .route("/Playback/BitrateTest", get(bitrate_test))
        .route(
            "/MediaInfo/PlaybackInfo/{id}",
            any(unavailable_legacy_playback_info),
        )
        .route(
            "/Items/{id}/PlaybackInfo",
            get(get_playback_info).post(get_playback_info_post),
        )
}

async fn unavailable_legacy_playback_info(method: Method, Path(id): Path<String>) -> Response {
    if method == Method::HEAD {
        let message = legacy_playback_info_not_found_message(&id);
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain")
            // Emby reports the would-be UTF-8 text body length for HEAD.
            // The item ID is part of that message, so a fixed value is wrong.
            .header(header::CONTENT_LENGTH, message.len().to_string())
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        legacy_playback_info_not_found_message(&id),
    )
        .into_response()
}

fn legacy_playback_info_not_found_message(id: &str) -> String {
    format!("找不到文件 “/MediaInfo/PlaybackInfo/{id}” 。")
}

async fn open_live_stream(
    Extension(_auth): Extension<AuthenticatedUser>,
    body: Option<Json<Value>>,
) -> AppResult<Response> {
    // A live source is not a video-library playback source.  Until Linlang
    // implements the real resource lifecycle, do not mint a fake stream ID.
    // The reference returns this literal for absent/invalid open keys, and an
    // object-reference failure for an unknown non-empty key.
    if body
        .as_ref()
        .and_then(|Json(value)| value.get("OpenToken"))
        .and_then(Value::as_str)
        .is_some_and(|token| !token.trim().is_empty())
    {
        return Err(AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "Object reference not set to an instance of an object.".into(),
        });
    }
    Err(AppError::PlainText {
        status: StatusCode::BAD_REQUEST,
        message: "key".into(),
    })
}

/// Closing or querying a non-existent live source returns 204 No Content on Emby
/// after validating that `LiveStreamId` was supplied.
async fn live_stream_noop(
    Extension(_auth): Extension<AuthenticatedUser>,
    RawQuery(query): RawQuery,
) -> AppResult<impl IntoResponse> {
    require_live_stream_id(query.as_deref())?;
    Ok(StatusCode::NO_CONTENT)
}

fn require_live_stream_id(query: Option<&str>) -> AppResult<()> {
    let live_stream_id = query_parameter_values(query, "LiveStreamId").join(",");
    if live_stream_id.trim().is_empty() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'id')".into(),
        });
    }
    Ok(())
}

async fn bitrate_test(
    Extension(_auth): Extension<AuthenticatedUser>,
    RawQuery(query): RawQuery,
) -> AppResult<Response> {
    let size = parse_bitrate_test_size(query.as_deref())?;
    let stream = ReaderStream::new(tokio::io::repeat(0).take(size));
    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", size.to_string())
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

fn parse_bitrate_test_size(query: Option<&str>) -> AppResult<u64> {
    let joined = query_parameter_values(query, "Size").join(",");
    if joined.trim().is_empty() {
        return Ok(102_400);
    }
    let value = joined.parse::<i64>().map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("The input string '{joined}' was not in a correct format."),
    })?;
    u64::try_from(value).map_err(|_| AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Arithmetic operation resulted in an overflow.".into(),
    })
}

fn query_parameter_values(query: Option<&str>, parameter: &str) -> Vec<String> {
    query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|part| part.split_once('='))
        .filter(|(name, value)| !value.is_empty() && name.eq_ignore_ascii_case(parameter))
        .map(|(_, value)| {
            urlencoding::decode(&value.replace('+', " "))
                .unwrap_or_else(|_| value.into())
                .into_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests;
