//! DynamicHlsService + VideoService + AudioService route handlers.

mod active_encodings;
mod bif;
mod hls_manifest;
mod hls_playlist;
mod hls_segment;
mod hls_subtitles;
mod params;
mod policy;
mod progressive;
mod resolve;

pub(crate) use active_encodings::*;
use bif::*;
use hls_manifest::*;
use hls_playlist::*;
use hls_segment::*;
use hls_subtitles::*;
use params::*;
use policy::*;
pub(crate) use progressive::*;
use resolve::*;

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Extension, OriginalUri, Path, Query, RawQuery, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use emby_app::direct_link::DirectLinkRequestType;
use emby_core::error::{AppError, AppResult};
use emby_media::{
    command::{HlsClock, TranscodeParams},
    strm::is_remote_target as is_remote_play_path,
};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::io::ReaderStream;

use crate::media_io::container_to_mime;
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::{is_well_formed_media_id, parse_media_id};
use crate::routes::access::{MediaPermissions, require_media_source_with_permissions};
use crate::routes::direct_link::{DirectLinkRequest, try_direct_link_redirect};
use crate::routes::encoding::configured_software_encoder_settings;
use crate::routes::range::RangePlan;
use crate::routes::subtitles::{self, SubtitleRequest};
use crate::state::ApiState;

fn query_token(auth: &AuthenticatedUser) -> String {
    urlencoding::encode(&auth.token).into_owned()
}

/// Direct markers and playback reports must refer to the same local STRM target.
pub(crate) fn clouddrive_local_media_path(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().and_then(local_clouddrive_target)
}

fn local_clouddrive_target(path: &str) -> Option<String> {
    (!is_remote_play_path(path)).then(|| path.to_owned())
}

fn bitrate_kbps(bits_per_second: Option<u32>) -> Option<u32> {
    bits_per_second.map(|value| value.div_ceil(1_000))
}

async fn configured_hardware_acceleration(
    state: &ApiState,
    video_codec: &str,
) -> Option<emby_media::hardware::HardwareAcceleration> {
    if !matches!(video_codec, "h264" | "hevc" | "av1") {
        return None;
    }

    state
        .transcode_manager
        .hardware_backend_for_codec(video_codec)
        .await
}

pub fn router() -> Router<ApiState> {
    Router::new()
        // Video streams (pre-routing NormalizeEmbyPath canonicalizes casing)
        .route(
            "/Videos/{id}/stream",
            get(video_stream).head(video_stream_head),
        )
        .route(
            "/Videos/{id}/stream.{container}",
            get(stream_container).head(stream_container_head),
        )
        .route(
            "/Videos/{id}/{stream_file_name}",
            get(video_stream_file).head(video_stream_file_head),
        )
        .route("/Videos/{id}/master.m3u8", get(hls_master).head(hls_master))
        .route(
            "/Videos/{id}/main.m3u8",
            get(hls_media_playlist).head(hls_media_playlist),
        )
        .route(
            "/Videos/{id}/live.m3u8",
            get(hls_media_playlist).head(hls_media_playlist),
        )
        .route("/Videos/{id}/subtitles.m3u8", get(hls_subtitles_playlist))
        .route(
            "/Videos/{id}/live_subtitles.m3u8",
            get(hls_subtitles_playlist),
        )
        .route("/Videos/{id}/index.bif", get(video_index_bif))
        .route(
            "/Videos/{id}/{segment_id}/stream.ts",
            get(|m, s, a, p, q| fixed_hls_segment(m, s, a, p, q, ".ts", "video/mp2t")),
        )
        .route(
            "/Videos/{id}/{segment_id}/stream.aac",
            get(|m, s, a, p, q| fixed_hls_segment(m, s, a, p, q, ".aac", "audio/aac")),
        )
        .route(
            "/Videos/{id}/hls1/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic),
        )
        .route(
            "/Videos/{id}/hls/{playlist_id}/{*segment_file}",
            get(hls_segment_dynamic).head(hls_segment_dynamic),
        )
        // Audio streams
        .route(
            "/Audio/{id}/stream",
            get(audio_stream).head(audio_stream_head),
        )
        .route(
            "/Audio/{id}/stream.{container}",
            get(stream_container).head(stream_container_head),
        )
        // Active encodings
        .route(
            "/Videos/ActiveEncodings",
            get(list_active_encodings)
                .head(list_active_encodings)
                .delete(cancel_active_encodings_handler),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct StreamQuery {
    media_source_id: Option<String>,
    device_id: Option<String>,
    play_session_id: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    audio_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    video_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    subtitle_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    current_subtitle_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    subtitle_segment_length: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    max_width: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    max_height: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    video_bit_rate: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_bit_rate: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_channels: Option<u32>,
    #[serde(deserialize_with = "crate::query::empty_u32_as_none")]
    audio_sample_rate: Option<u32>,
    #[serde(flatten)]
    timing: StreamTiming,
    container: Option<String>,
    #[serde(rename = "Static")]
    static_param: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct StreamTiming {
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    #[serde(
        alias = "vttTimestampMap",
        alias = "vtttimestampmap",
        deserialize_with = "crate::query::empty_i64_as_none"
    )]
    vtt_timestamp_map: Option<i64>,
}

impl StreamTiming {
    fn start_time_secs(&self) -> Option<f64> {
        self.start_time_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks as f64 / 10_000_000.0)
    }

    fn hls_clock(&self) -> HlsClock {
        HlsClock::new(self.start_time_secs(), self.vtt_timestamp_map)
    }
}

#[cfg(test)]
mod tests;
