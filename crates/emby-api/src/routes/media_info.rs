//! MediaInfoService + LiveStreamsService route handlers.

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
    enums::{MediaProtocol, MediaSourceType, MediaStreamType},
    media_source::{MediaSourceInfo, MediaStream},
};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;

use crate::media_io::media_source_for_probe;
use crate::middleware::auth::AuthenticatedUser;
use crate::resource_ids::parse_media_id;
use crate::routes::access::{parse_emby_query_user_id, require_item_access};
use crate::routes::items::{
    display_media_source_name, normalize_media_sources, normalize_media_streams,
};
use crate::state::ApiState;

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

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaybackInfoGetQuery {
    user_id: Option<String>,
    media_source_id: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    start_time_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    audio_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    subtitle_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    max_streaming_bitrate: Option<i64>,
    #[serde(deserialize_with = "empty_bool_as_none")]
    is_playback: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaybackInfoPostQuery {
    #[serde(flatten)]
    query: PlaybackInfoGetQuery,
    enable_direct_play: Option<bool>,
    enable_direct_stream: Option<bool>,
    enable_transcoding: Option<bool>,
}

#[derive(Debug, Default)]
struct PlaybackInfoQuery {
    user_id: Option<String>,
    media_source_id: Option<String>,
    media_source_id_from_body: bool,
    start_time_ticks: Option<i64>,
    audio_stream_index: Option<i32>,
    subtitle_stream_index: Option<i32>,
    max_streaming_bitrate: Option<i64>,
    is_playback: Option<bool>,
    enable_direct_play: Option<bool>,
    enable_direct_stream: Option<bool>,
    enable_transcoding: Option<bool>,
}

impl From<PlaybackInfoGetQuery> for PlaybackInfoQuery {
    fn from(query: PlaybackInfoGetQuery) -> Self {
        Self {
            user_id: query.user_id,
            media_source_id: query.media_source_id,
            start_time_ticks: query.start_time_ticks,
            audio_stream_index: query.audio_stream_index,
            subtitle_stream_index: query.subtitle_stream_index,
            max_streaming_bitrate: query.max_streaming_bitrate,
            is_playback: query.is_playback,
            ..Default::default()
        }
    }
}

impl From<PlaybackInfoPostQuery> for PlaybackInfoQuery {
    fn from(query: PlaybackInfoPostQuery) -> Self {
        let mut result = Self::from(query.query);
        result.enable_direct_play = query.enable_direct_play;
        result.enable_direct_stream = query.enable_direct_stream;
        result.enable_transcoding = query.enable_transcoding;
        result
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaybackDeviceProfile {
    #[serde(default, deserialize_with = "json_i64_or_string")]
    max_streaming_bitrate: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct PlaybackInfoRequestBody {
    user_id: Option<String>,
    media_source_id: Option<String>,
    #[serde(default, deserialize_with = "json_i64_or_string")]
    start_time_ticks: Option<i64>,
    #[serde(default, deserialize_with = "json_i32_or_string")]
    audio_stream_index: Option<i32>,
    #[serde(default, deserialize_with = "json_i32_or_string")]
    subtitle_stream_index: Option<i32>,
    #[serde(default, deserialize_with = "json_i64_or_string")]
    max_streaming_bitrate: Option<i64>,
    #[serde(default, deserialize_with = "json_bool_or_string")]
    is_playback: Option<bool>,
    enable_direct_play: Option<bool>,
    enable_direct_stream: Option<bool>,
    enable_transcoding: Option<bool>,
    device_profile: Option<PlaybackDeviceProfile>,
}

fn empty_bool_as_none<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    let Some(value) = raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    if value.eq_ignore_ascii_case("true") {
        Ok(Some(true))
    } else if value.eq_ignore_ascii_case("false") {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

fn json_bool_or_string<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(value)),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "" => Ok(None),
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            _ => Err(D::Error::custom("expected a boolean or string")),
        },
        _ => Err(D::Error::custom("expected a boolean or string")),
    }
}

fn json_i64_or_string<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(value)) => value
            .as_i64()
            .ok_or_else(|| D::Error::custom("expected an integer"))
            .map(Some),
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                value.parse::<i64>().map(Some).map_err(D::Error::custom)
            }
        }
        _ => Err(D::Error::custom("expected an integer or string")),
    }
}

fn json_i32_or_string<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    json_i64_or_string(deserializer).and_then(|value| {
        value
            .map(|value| i32::try_from(value).map_err(D::Error::custom))
            .transpose()
    })
}

impl PlaybackInfoQuery {
    fn merge_post_body(&mut self, request: PlaybackInfoRequestBody) {
        if request.user_id.is_some() {
            self.user_id = request.user_id;
        }
        if request.media_source_id.is_some() {
            self.media_source_id = request.media_source_id;
            self.media_source_id_from_body = true;
        }
        if request.start_time_ticks.is_some() {
            self.start_time_ticks = request.start_time_ticks;
        }
        if request.audio_stream_index.is_some() {
            self.audio_stream_index = request.audio_stream_index;
        }
        if request.subtitle_stream_index.is_some() {
            self.subtitle_stream_index = request.subtitle_stream_index;
        }
        if request.max_streaming_bitrate.is_some() {
            self.max_streaming_bitrate = request.max_streaming_bitrate;
        } else if self.max_streaming_bitrate.is_none()
            && let Some(profile_max) = request
                .device_profile
                .and_then(|profile| profile.max_streaming_bitrate)
        {
            self.max_streaming_bitrate = Some(profile_max);
        }
        if request.enable_direct_play.is_some() {
            self.enable_direct_play = request.enable_direct_play;
        }
        if request.enable_direct_stream.is_some() {
            self.enable_direct_stream = request.enable_direct_stream;
        }
        if request.enable_transcoding.is_some() {
            self.enable_transcoding = request.enable_transcoding;
        }
        if request.is_playback.is_some() {
            self.is_playback = request.is_playback;
        }
    }
}

async fn get_playback_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<PlaybackInfoGetQuery>,
) -> AppResult<impl IntoResponse> {
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    build_playback_info_inner(&state, &auth, &id, item_id, q.into()).await
}

async fn get_playback_info_post(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<PlaybackInfoPostQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let mut q: PlaybackInfoQuery = q.into();
    let (request, request_body) = parse_playback_info_request(&headers, &body);
    q.merge_post_body(request);
    tracing::debug!(
        item_id = %id,
        user_id = ?q.user_id,
        media_source_id = ?q.media_source_id,
        playback_request = %redacted_json_for_log(&request_body),
        "PlaybackInfo POST request body"
    );
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    build_playback_info_inner(&state, &auth, &id, item_id, q).await
}

fn parse_playback_info_request(
    headers: &HeaderMap,
    body: &[u8],
) -> (PlaybackInfoRequestBody, Value) {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !is_json || body.is_empty() {
        return (PlaybackInfoRequestBody::default(), Value::Null);
    }

    // PlaybackInfo is lenient in Emby: an unusable JSON body behaves exactly
    // like an empty request, but a valid JSON object contributes its fields.
    let body = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let request = serde_json::from_value(body.clone()).unwrap_or_default();
    (request, body)
}

fn redacted_json_for_log(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    let redacted = lower.contains("token")
                        || lower.contains("api_key")
                        || lower.contains("apikey")
                        || lower.contains("password")
                        || lower.contains("secret");
                    if redacted {
                        (key.clone(), json!("***"))
                    } else {
                        (key.clone(), redacted_json_for_log(value))
                    }
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(redacted_json_for_log).collect()),
        other => other.clone(),
    }
}

async fn build_playback_info_inner(
    state: &ApiState,
    auth: &AuthenticatedUser,
    id: &str,
    item_id: i64,
    q: PlaybackInfoQuery,
) -> AppResult<Json<Value>> {
    let user_id = parse_emby_query_user_id(q.user_id.as_deref())?.unwrap_or(auth.user_id);
    if !auth.is_admin && user_id != auth.user_id {
        return Err(AppError::Forbidden(
            "Cannot request playback info for another user".into(),
        ));
    }
    let row = require_item_access(state, user_id, item_id).await?;
    let playback_allowed =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnableMediaPlayback")
            .await?
            .is_none();
    if !playback_allowed {
        return Ok(Json(json!({
            "MediaSources": [],
            "ErrorCode": "NotAllowed",
        })));
    }
    let video_transcoding_allowed = crate::routes::access::policy_denied_user_name(
        state,
        user_id,
        "EnableVideoPlaybackTranscoding",
    )
    .await?
    .is_none();
    let audio_transcoding_allowed = crate::routes::access::policy_denied_user_name(
        state,
        user_id,
        "EnableAudioPlaybackTranscoding",
    )
    .await?
    .is_none();
    let remuxing_allowed =
        crate::routes::access::policy_denied_user_name(state, user_id, "EnablePlaybackRemuxing")
            .await?
            .is_none();
    let allow_direct_play = q.enable_direct_play.unwrap_or(true);
    let allow_direct_stream = q.enable_direct_stream.unwrap_or(true);
    let allow_transcoding = q.enable_transcoding.unwrap_or(true)
        && (video_transcoding_allowed || audio_transcoding_allowed || remuxing_allowed);

    let play_session_id = uuid::Uuid::new_v4().to_string();
    let mut version_rows = match row.r#type.as_str() {
        "Movie" => emby_db::repo::items::get_by_entity_ids(&state.db, &[row.entity_id]).await?,
        "Episode" => emby_db::repo::items::get_by_entity_ids(&state.db, &[row.entity_id]).await?,
        _ => vec![row.clone()],
    };
    hydrate_strm_mediainfo_sidecars_inline(state, &mut version_rows).await;
    queue_missing_playback_media_info(state, &version_rows).await;
    let mut media_sources = version_rows
        .iter()
        .flat_map(playback_media_sources_for_row)
        .collect::<Vec<_>>();

    if let Some(requested_media_source_id) = q.media_source_id.as_deref() {
        if let Some(index) = media_sources
            .iter()
            .position(|source| source.id.as_deref() == Some(requested_media_source_id))
        {
            media_sources = vec![media_sources.remove(index)];
        } else if q.media_source_id_from_body {
            return Ok(Json(json!({
                "MediaSources": [],
                "ErrorCode": "NoCompatibleStream",
            })));
        }
    }

    let (enable_subtitle_extraction, global_track_prefs) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enable_subtitle_extraction,
            rt.playback_track_preferences.clone(),
        )
    };
    let (effective_prefs, remembered) =
        load_track_selection_context(state, user_id, &row, &global_track_prefs).await?;
    let source_ctx = PlaybackSourceConfigContext {
        fallback_item_id: id,
        play_session_id: &play_session_id,
        device_id: &auth.device_id,
        token: &auth.token,
        query: &q,
        enable_subtitle_extraction,
        allow_direct_play,
        allow_direct_stream,
        allow_transcoding,
        video_transcoding_allowed,
        audio_transcoding_allowed,
        effective_prefs: &effective_prefs,
        remembered: &remembered,
    };
    let mut track_selections = Vec::with_capacity(media_sources.len());
    for source in &mut media_sources {
        let default_selected = emby_app::track_selection::select_default_tracks(
            &source.media_streams,
            source.path.as_deref(),
            &effective_prefs,
            &remembered,
            None,
            None,
        );
        let allow_embedded_extraction =
            source_allows_embedded_subtitle_extraction(state, row.library_id, source, &source_ctx)
                .await;
        let selected =
            configure_media_source_for_playback(source, &source_ctx, allow_embedded_extraction);
        track_selections.push((default_selected, selected));
    }
    persist_playback_info_track_selections(
        state,
        user_id,
        &row,
        &media_sources,
        &track_selections,
        &q,
        &effective_prefs,
    )
    .await;

    let media_sources_json: Vec<Value> = media_sources
        .into_iter()
        .map(|source| {
            let mut value = serde_json::to_value(source).unwrap_or_else(|_| json!({}));
            if let Some(obj) = value.as_object_mut() {
                obj.remove("VideoType");
                obj.entry("ItemId").or_insert_with(|| json!(id));
                obj.insert("AddApiKeyToDirectStreamUrl".into(), json!(false));
                obj.insert("ReadAtNativeFramerate".into(), json!(false));
            }
            value
        })
        .collect();

    Ok(Json(json!({
        "MediaSources": media_sources_json,
        "PlaySessionId": play_session_id,
    })))
}

struct PlaybackSourceConfigContext<'a> {
    fallback_item_id: &'a str,
    play_session_id: &'a str,
    device_id: &'a str,
    token: &'a str,
    query: &'a PlaybackInfoQuery,
    enable_subtitle_extraction: bool,
    allow_direct_play: bool,
    allow_direct_stream: bool,
    allow_transcoding: bool,
    video_transcoding_allowed: bool,
    audio_transcoding_allowed: bool,
    effective_prefs: &'a emby_app::track_selection::EffectiveTrackPreferences,
    remembered: &'a emby_app::track_selection::RememberedTracks,
}

async fn load_track_selection_context(
    state: &ApiState,
    user_id: uuid::Uuid,
    row: &emby_db::models::MediaItemRow,
    global_track_prefs: &emby_core::state::PlaybackTrackPreferences,
) -> AppResult<(
    emby_app::track_selection::EffectiveTrackPreferences,
    emby_app::track_selection::RememberedTracks,
)> {
    let user_config = emby_db::repo::users::get_by_id(&state.db, user_id)
        .await?
        .map(|user| user.configuration)
        .unwrap_or_else(|| json!({}));
    let effective_prefs = emby_app::track_selection::EffectiveTrackPreferences::resolve(
        global_track_prefs,
        &user_config,
    );
    let remembered = if effective_prefs.remember_audio_selections
        || effective_prefs.remember_subtitle_selections
    {
        let remembered_rows = emby_db::repo::track_selections::get_for_playback(
            &state.db,
            user_id,
            row.id,
            row.series_id,
        )
        .await
        .unwrap_or_default();
        emby_app::track_selection::RememberedTracks::from_rows(&remembered_rows)
    } else {
        emby_app::track_selection::RememberedTracks::from_rows(&[])
    };
    Ok((effective_prefs, remembered))
}

struct CachedCloudDriveMounts {
    owner: std::sync::Weak<emby_clouddrive::CloudDriveService>,
    identity: emby_clouddrive::config::ConnectionIdentity,
    prefixes: Vec<String>,
    expires_at: std::time::Instant,
}

static CLOUDDRIVE_MOUNT_PREFIX_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, CachedCloudDriveMounts>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

fn path_matches_clouddrive_prefixes(
    path: &str,
    overrides_raw: &str,
    mounted_server_prefixes: &[String],
) -> bool {
    use emby_clouddrive::path::{PathFormat, parse_prefix_overrides};

    for rule in parse_prefix_overrides(overrides_raw) {
        if PathFormat::is_under(path, &rule.to).is_some()
            || PathFormat::is_under(path, &rule.from).is_some()
        {
            return true;
        }
    }
    mounted_server_prefixes
        .iter()
        .any(|prefix| PathFormat::is_under(path, prefix).is_some())
}

pub(crate) fn path_matches_enabled_direct_link(
    config: &emby_app::direct_link::DirectLinkConfig,
    library_id: Option<i64>,
    path: &str,
) -> bool {
    use emby_dto::admin::DirectLinkNetworkPolicy;

    if config.library_ids.is_empty()
        && config.path_prefixes.is_empty()
        && config.network_policy == DirectLinkNetworkPolicy::WanOnly
    {
        return false;
    }
    config.matches_scope(library_id, path, false, false)
}

pub(crate) async fn is_path_managed_by_clouddrive(state: &ApiState, path: &str) -> bool {
    use emby_core::concurrency::lock_unpoisoned;
    use std::time::{Duration, Instant};

    let cd_cfg = state.clouddrive.config();
    if !cd_cfg.is_configured() {
        return false;
    }
    if path_matches_clouddrive_prefixes(path, &cd_cfg.path_prefix_overrides, &[]) {
        return true;
    }

    let key = std::sync::Arc::as_ptr(&state.clouddrive) as usize;
    let identity = cd_cfg.connection_identity();
    let now = Instant::now();
    if let Some(cached) = lock_unpoisoned(&CLOUDDRIVE_MOUNT_PREFIX_CACHE)
        .get(&key)
        .filter(|entry| entry.identity == identity && entry.expires_at > now)
        .map(|entry| entry.prefixes.clone())
    {
        return path_matches_clouddrive_prefixes(path, &cd_cfg.path_prefix_overrides, &cached);
    }

    let fetched = tokio::time::timeout(
        Duration::from_millis(500),
        state.clouddrive.get_path_mappings(),
    )
    .await;
    let (prefixes, ttl) = match fetched {
        Ok(dto) if dto.error.is_none() => {
            let mounted: Vec<String> = dto
                .mappings
                .into_iter()
                .filter(|m| m.is_mounted && !m.server_prefix.is_empty())
                .map(|m| m.server_prefix)
                .collect();
            (mounted, Duration::from_secs(60))
        }
        _ => (Vec::new(), Duration::from_secs(10)),
    };

    {
        let mut cache = lock_unpoisoned(&CLOUDDRIVE_MOUNT_PREFIX_CACHE);
        if cache.len() >= 64 {
            cache.retain(|_, v| v.owner.strong_count() > 0 && v.expires_at > now);
        }
        cache.insert(
            key,
            CachedCloudDriveMounts {
                owner: std::sync::Arc::downgrade(&state.clouddrive),
                identity,
                prefixes: prefixes.clone(),
                expires_at: Instant::now() + ttl,
            },
        );
    }

    path_matches_clouddrive_prefixes(path, &cd_cfg.path_prefix_overrides, &prefixes)
}

async fn source_allows_embedded_subtitle_extraction(
    state: &ApiState,
    library_id: i64,
    source: &MediaSourceInfo,
    ctx: &PlaybackSourceConfigContext<'_>,
) -> bool {
    if !ctx.enable_subtitle_extraction || source.is_remote {
        return false;
    }
    let Some(path) = source
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return true;
    };
    if emby_media::strm::MediaSource::from_resolved_strm_target(path).is_remote() {
        return false;
    }
    if path_matches_enabled_direct_link(&state.direct_link.config(), Some(library_id), path) {
        return false;
    }
    if is_path_managed_by_clouddrive(state, path).await {
        return false;
    }
    true
}

fn configure_media_source_for_playback(
    source: &mut MediaSourceInfo,
    ctx: &PlaybackSourceConfigContext<'_>,
    allow_embedded_extraction: bool,
) -> emby_app::track_selection::SelectedTracks {
    let source_item_id = source
        .item_id
        .clone()
        .unwrap_or_else(|| ctx.fallback_item_id.to_string());
    source.item_id.get_or_insert_with(|| source_item_id.clone());
    let source_id = source
        .id
        .get_or_insert_with(|| format!("mediasource_{source_item_id}"))
        .clone();
    let is_remote_source = source.is_remote
        || source.path.as_deref().is_some_and(|path| {
            emby_media::strm::MediaSource::from_resolved_strm_target(path).is_remote()
        });
    let allow_embedded_extraction = allow_embedded_extraction && !is_remote_source;
    let selected = emby_app::track_selection::select_default_tracks(
        &source.media_streams,
        source.path.as_deref(),
        ctx.effective_prefs,
        ctx.remembered,
        ctx.query.audio_stream_index,
        ctx.query.subtitle_stream_index,
    );
    source.default_audio_stream_index = selected.audio_index;
    source.default_subtitle_stream_index = selected.subtitle_index;
    for stream in &mut source.media_streams {
        if stream.stream_type != Some(MediaStreamType::Subtitle) {
            continue;
        }
        configure_subtitle_delivery(
            stream,
            &source_item_id,
            &source_id,
            ctx.token,
            allow_embedded_extraction,
        );
    }
    let exceeds_max_bitrate = ctx
        .query
        .max_streaming_bitrate
        .filter(|&limit| limit > 0)
        .is_some_and(|limit| source.bitrate.is_some_and(|br| i64::from(br) > limit));
    source.supports_transcoding &= ctx.allow_transcoding;
    source.supports_direct_play &= ctx.allow_direct_play && !exceeds_max_bitrate;
    source.supports_direct_stream &= ctx.allow_direct_stream && !exceeds_max_bitrate;

    if source.supports_direct_stream && source.direct_stream_url.is_none() {
        source.direct_stream_url = Some(build_direct_stream_url(
            &source_item_id,
            direct_stream_container(source),
            ctx.device_id,
            &source_id,
            ctx.play_session_id,
            ctx.token,
        ));
    } else if !source.supports_direct_stream {
        source.direct_stream_url = None;
    }
    if source.supports_transcoding {
        if source.transcoding_url.is_none() {
            let transcode_subtitle_index = ctx
                .query
                .subtitle_stream_index
                .and(source.default_subtitle_stream_index);
            source.transcoding_url = Some(build_transcoding_url(
                &source_item_id,
                ctx.device_id,
                &source_id,
                ctx.play_session_id,
                ctx.token,
                ctx.query,
                source.default_audio_stream_index,
                transcode_subtitle_index,
                ctx.video_transcoding_allowed,
                ctx.audio_transcoding_allowed,
            ));
        }
        source
            .transcoding_sub_protocol
            .get_or_insert_with(|| "hls".to_string());
        source
            .transcoding_container
            .get_or_insert_with(|| "ts".to_string());
    } else {
        source.transcoding_url = None;
        source.transcoding_sub_protocol = None;
        source.transcoding_container = None;
    }
    selected
}

async fn persist_playback_info_track_selections(
    state: &ApiState,
    user_id: uuid::Uuid,
    row: &emby_db::models::MediaItemRow,
    media_sources: &[MediaSourceInfo],
    track_selections: &[(
        emby_app::track_selection::SelectedTracks,
        emby_app::track_selection::SelectedTracks,
    )],
    q: &PlaybackInfoQuery,
    prefs: &emby_app::track_selection::EffectiveTrackPreferences,
) {
    if q.is_playback != Some(true) {
        return;
    }
    let row_id_str = row.id.to_string();
    let Some((source, &(default_selected, selected))) = media_sources
        .iter()
        .zip(track_selections)
        .find(|(source, _)| source.item_id.as_deref() == Some(row_id_str.as_str()))
        .or_else(|| media_sources.first().zip(track_selections.first()))
    else {
        return;
    };
    let save_audio = q.audio_stream_index.filter(|_| {
        prefs.remember_audio_selections && selected.audio_index != default_selected.audio_index
    });
    let save_subtitle = q.subtitle_stream_index.filter(|_| {
        prefs.remember_subtitle_selections
            && selected.subtitle_index != default_selected.subtitle_index
    });
    if save_audio.is_none() && save_subtitle.is_none() {
        return;
    }
    if let Some(audio_index) = save_audio
        && let Some(stream) = source.media_streams.iter().find(|stream| {
            stream.index == audio_index && stream.stream_type == Some(MediaStreamType::Audio)
        })
    {
        let fingerprint = emby_app::track_selection::TrackFingerprint::from_stream(
            stream,
            source.path.as_deref(),
        );
        persist_track_fingerprint(state, user_id, row.id, row.series_id, "audio", &fingerprint)
            .await;
    }
    if let Some(sub_index) = save_subtitle
        && let Some(fingerprint) = subtitle_fingerprint_for_index(source, sub_index)
    {
        persist_track_fingerprint(
            state,
            user_id,
            row.id,
            row.series_id,
            "subtitle",
            &fingerprint,
        )
        .await;
    }
}

fn subtitle_fingerprint_for_index(
    source: &MediaSourceInfo,
    subtitle_index: i32,
) -> Option<emby_app::track_selection::TrackFingerprint> {
    if subtitle_index < 0 {
        return Some(emby_app::track_selection::TrackFingerprint::disabled());
    }
    source
        .media_streams
        .iter()
        .find(|stream| {
            stream.index == subtitle_index && stream.stream_type == Some(MediaStreamType::Subtitle)
        })
        .map(|stream| {
            emby_app::track_selection::TrackFingerprint::from_stream(stream, source.path.as_deref())
        })
}

async fn persist_track_fingerprint(
    state: &ApiState,
    user_id: uuid::Uuid,
    item_id: i64,
    series_id: Option<i64>,
    track_type: &str,
    fingerprint: &emby_app::track_selection::TrackFingerprint,
) {
    let selection = match serde_json::to_value(fingerprint) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                %user_id,
                item_id,
                track_type,
                %error,
                "Failed to serialize playback track fingerprint"
            );
            return;
        }
    };
    if let Err(error) = emby_db::repo::track_selections::upsert_for_item_and_series(
        &state.db, user_id, item_id, series_id, track_type, &selection,
    )
    .await
    {
        tracing::warn!(
            %user_id,
            item_id,
            ?series_id,
            track_type,
            %error,
            "Failed to persist playback track selection"
        );
    }
}

fn configure_subtitle_delivery(
    stream: &mut MediaStream,
    item_id: &str,
    source_id: &str,
    token: &str,
    allow_embedded_extraction: bool,
) {
    use emby_dto::enums::SubtitleDeliveryMethod;

    if stream.is_external_url == Some(true) && stream.delivery_url.is_some() {
        return;
    }
    let has_external_path =
        stream.is_external || stream.path.as_deref().is_some_and(|path| !path.is_empty());
    if !has_external_path && !allow_embedded_extraction {
        stream.supports_external_stream = false;
        stream.delivery_url = None;
        stream.is_external_url = Some(false);
        stream.delivery_method = Some(SubtitleDeliveryMethod::Embed);
        return;
    }
    let Some(extension) = emby_media::subtitle::delivery_extension(
        stream.codec.as_deref(),
        stream.path.as_deref(),
        stream.is_external,
    ) else {
        stream.supports_external_stream = false;
        stream.delivery_url = None;
        if stream.delivery_method == Some(SubtitleDeliveryMethod::External) {
            stream.delivery_method = None;
        }
        return;
    };
    stream.supports_external_stream = true;
    stream.is_external_url = Some(false);
    stream
        .delivery_method
        .get_or_insert(SubtitleDeliveryMethod::External);
    stream.delivery_url = Some(build_subtitle_delivery_url(
        item_id,
        source_id,
        stream.index,
        extension,
        token,
    ));
}

fn build_subtitle_delivery_url(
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

fn direct_stream_container(source: &MediaSourceInfo) -> &str {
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

fn build_direct_stream_url(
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

#[cfg(test)]
fn resolve_audio_stream_index(source: &MediaSourceInfo, requested: Option<i32>) -> Option<i32> {
    let mut audio_indices = source
        .media_streams
        .iter()
        .filter(|stream| stream.stream_type == Some(MediaStreamType::Audio) && stream.index >= 0)
        .map(|stream| stream.index);
    [requested, source.default_audio_stream_index]
        .into_iter()
        .flatten()
        .find(|index| audio_indices.clone().any(|audio| audio == *index))
        .or_else(|| audio_indices.next())
}

#[allow(clippy::too_many_arguments)]
fn build_transcoding_url(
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

fn playback_media_sources_for_row(row: &emby_db::models::MediaItemRow) -> Vec<MediaSourceInfo> {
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

/// Queue missing media-info probes without holding the caller open. Emby
/// returns the current item immediately and fills technical facts in the
/// background; this is important for remote STRM files where ffprobe may wait
/// on a cloud drive.
pub(crate) async fn queue_missing_playback_media_info(
    state: &ApiState,
    rows: &[emby_db::models::MediaItemRow],
) {
    let affected_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    for row in rows {
        if !media_info_is_missing(row) {
            continue;
        }
        let state = state.clone();
        let row = row.clone();
        let affected_ids = affected_ids.clone();
        let Some(probe_claim) = state.try_claim_media_info_probe(row.id) else {
            continue;
        };
        tokio::spawn(async move {
            let _probe_claim = probe_claim;
            match probe_media_info_on_demand(&state, &row).await {
                Ok(Some(_)) => {
                    // Only invalidate detail entries for this item/version
                    // group so a single background probe does not flush global
                    // home/browse caches for all concurrent users.
                    state.invalidate_item_detail_caches(&affected_ids).await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(item_id = %row.id, error = %error, "Background media probe failed")
                }
            }
        });
    }
}

fn media_info_is_missing(row: &emby_db::models::MediaItemRow) -> bool {
    if !matches!(
        row.r#type.as_str(),
        "Movie" | "Episode" | "Video" | "Trailer"
    ) {
        return false;
    }
    let sources = match row.media_sources.as_array() {
        Some(arr) => arr.as_slice(),
        None => {
            if !row.media_sources.is_null() {
                tracing::warn!(
                    item_id = %row.id,
                    "media_sources JSONB is not an array; skipping automatic re-probe"
                );
                return false;
            }
            &[]
        }
    };
    let streams = match row.media_streams.as_array() {
        Some(arr) => arr.as_slice(),
        None => {
            if !row.media_streams.is_null() {
                tracing::warn!(
                    item_id = %row.id,
                    "media_streams JSONB is not an array; skipping automatic re-probe"
                );
                return false;
            }
            &[]
        }
    };
    let size = sources
        .iter()
        .filter_map(|source| source.get("Size").and_then(Value::as_i64))
        .chain(row.size)
        .max()
        .unwrap_or(0);
    let is_audio_or_video = |stream: &Value| {
        stream
            .get("Type")
            .and_then(Value::as_str)
            .is_some_and(|kind| {
                kind.eq_ignore_ascii_case("Video") || kind.eq_ignore_ascii_case("Audio")
            })
    };
    let has_audio_or_video = streams.iter().any(is_audio_or_video)
        || sources.iter().any(|source| {
            source
                .get("MediaStreams")
                .and_then(Value::as_array)
                .is_some_and(|s| s.iter().any(is_audio_or_video))
        });
    let is_remote = row
        .play_path()
        .is_some_and(|p| p.trim_start().contains("://"));
    !media_info_facts_are_complete(is_remote, size, has_audio_or_video)
}

fn media_info_facts_are_complete(is_remote: bool, size: i64, has_audio_or_video: bool) -> bool {
    if !has_audio_or_video {
        return false;
    }
    is_remote || size > 0
}

/// Synchronously load local or central mirrored `-mediainfo.json` sidecars
/// for items with missing technical metadata. Because the sidecar is a tiny
/// local JSON file, this returns complete MediaStreams/RunTimeTicks on the very
/// first `PlaybackInfo` call without opening the media file or remote stream.
async fn hydrate_strm_mediainfo_sidecars_inline(
    state: &ApiState,
    rows: &mut [emby_db::models::MediaItemRow],
) {
    let prefer_sidecar = state
        .runtime_config
        .read()
        .await
        .enhancements
        .prefer_strm_mediainfo_sidecar;
    if !prefer_sidecar {
        return;
    }
    let data_dir = state.config.data_dir.clone();
    let mut hydrated_any = false;
    for row in rows.iter_mut() {
        if !media_info_is_missing(row) {
            continue;
        }
        let Some(media_path) = row
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        else {
            continue;
        };
        let target = match media_source_for_probe(row).await {
            Ok(Some(source)) => source.as_ffmpeg_input(),
            _ => continue,
        };
        let Some(probe_result) = emby_media::probe::probe_mediainfo_sidecar(
            std::path::Path::new(media_path),
            &target,
            Some(&data_dir),
        )
        .await
        else {
            continue;
        };
        if !probe_result.is_complete_for_playback() {
            tracing::debug!(
                item_id = %row.id,
                path = media_path,
                "Skipping incomplete mediainfo sidecar during inline PlaybackInfo hydration"
            );
            continue;
        }
        let item_lock = state.media_info_probe_lock(row.id);
        let _item_guard = item_lock.lock().await;
        match persist_probe_result(state, row, &probe_result).await {
            Ok((Some(updated), true)) => {
                *row = updated;
                hydrated_any = true;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    item_id = %row.id,
                    %error,
                    "Failed to persist mediainfo sidecar during PlaybackInfo"
                );
            }
        }
    }
    if hydrated_any {
        let affected_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        state.invalidate_item_detail_caches(&affected_ids).await;
    }
}

async fn persist_probe_result(
    state: &ApiState,
    current: &emby_db::models::MediaItemRow,
    probe_result: &emby_media::probe::ProbeResult,
) -> AppResult<(Option<emby_db::models::MediaItemRow>, bool)> {
    let source_info = &probe_result.source_info;
    let has_audio_or_video = probe_result.has_av_stream();
    if !media_info_facts_are_complete(
        source_info.is_remote,
        source_info.size.unwrap_or(0),
        has_audio_or_video,
    ) {
        tracing::warn!(
            item_id = %current.id,
            name = %current.name,
            "On-demand media probe returned incomplete information"
        );
        return Ok((Some(current.clone()), false));
    }
    emby_db::repo::items::persist_probed_media(&state.db, current.id, &probe_result.to_db_fields())
        .await?;
    tracing::info!(item_id = %current.id, name = %current.name, "Probed missing media info on demand");

    Ok((
        emby_db::repo::items::get_by_id(&state.db, current.id).await?,
        true,
    ))
}

async fn probe_media_info_on_demand(
    state: &ApiState,
    row: &emby_db::models::MediaItemRow,
) -> AppResult<Option<emby_db::models::MediaItemRow>> {
    // PlaybackInfo is commonly requested more than once while a client opens
    // an item.  Serialize probes for this item, then re-read after waiting so
    // followers reuse the first request's persisted result instead of opening
    // the same local file or remote STRM target again.
    let item_lock = state.media_info_probe_lock(row.id);
    let _item_guard = item_lock.lock().await;

    let Some(current) = emby_db::repo::items::get_by_id(&state.db, row.id).await? else {
        return Ok(None);
    };
    if !media_info_is_missing(&current) {
        return Ok(Some(current));
    }

    let Some(source) = crate::media_io::media_source_for_probe(&current).await? else {
        return Ok(Some(current));
    };
    let (prefer_sidecar, persist_mode) = {
        let rt = state.runtime_config.read().await;
        (
            rt.enhancements.prefer_strm_mediainfo_sidecar,
            rt.enhancements.persist_media_info_mode,
        )
    };
    let Some(resolved) =
        emby_media::probe::resolve_media_probe(emby_media::probe::MediaProbeRequest {
            intent: emby_media::probe::ProbeIntent::Playback,
            source: &source,
            media_path: current.path.as_deref().map(std::path::Path::new),
            data_dir: &state.config.data_dir,
            prefer_sidecar,
            persist_mode,
            allow_live_probe: true,
            allow_remote_strm_probe: true,
            remote_strm_interval_ms: 0,
            probe_semaphore: &state.probe_semaphore,
            background_cpu_budget: None,
            background_probe_gate: None,
            remote_strm_throttle: None,
            known_sibling_sidecar: None,
            check_central_sidecar: true,
            known_local_file_size: None,
        })
        .await?
    else {
        return Ok(Some(current));
    };
    let (updated, _) = persist_probe_result(state, &current, &resolved.result).await?;
    Ok(updated)
}

fn is_strm_item_row(row: &emby_db::models::MediaItemRow) -> bool {
    row.path.as_deref().is_some_and(|path| {
        std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
    }) || row.strm_target().is_some()
}

fn strm_target(row: &emby_db::models::MediaItemRow) -> Option<String> {
    row.play_path().map(str::to_string)
}

fn media_protocol_for_path(path: &str) -> (MediaProtocol, bool) {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        (MediaProtocol::Http, true)
    } else if lower.starts_with("rtmp://") {
        (MediaProtocol::Rtmp, true)
    } else if lower.starts_with("rtsp://") {
        (MediaProtocol::Rtsp, true)
    } else if lower.starts_with("ftp://") {
        (MediaProtocol::Ftp, true)
    } else if lower.starts_with("mms://") {
        (MediaProtocol::Mms, true)
    } else {
        (MediaProtocol::File, false)
    }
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
        .and_then(normalize_container_name)
}

fn normalize_container_name(container: &str) -> Option<String> {
    let trimmed = container.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(match trimmed.to_ascii_lowercase().as_str() {
        "matroska" => "mkv".into(),
        "quicktime" | "mov,mp4,m4a,3gp,3g2,mj2" => "mp4".into(),
        other => other.into(),
    })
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
                .and_then(normalize_container_name)
        })
        .or_else(|| {
            row.container
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("strm"))
                .and_then(normalize_container_name)
        })
        .or_else(|| strm_target(row).and_then(|path| container_from_path(&path)))
}

fn normalize_strm_playback_media_sources(
    mut sources: Vec<MediaSourceInfo>,
    row: &emby_db::models::MediaItemRow,
    streams: &[MediaStream],
) -> Vec<MediaSourceInfo> {
    if sources.is_empty() {
        sources.push(MediaSourceInfo::default());
    }

    let target = strm_target(row);
    let (protocol, is_remote) = target
        .as_deref()
        .map(media_protocol_for_path)
        .unwrap_or((MediaProtocol::File, false));
    let container = strm_playback_container(&sources, row);

    for source in &mut sources {
        source.id = Some(format!("mediasource_{}", row.id));
        source.item_id = Some(row.id.to_string());
        source.path = target.clone();
        source.protocol = Some(protocol.clone());
        source.source_type.get_or_insert(MediaSourceType::Default);
        source.container = source
            .container
            .clone()
            .filter(|v| !v.eq_ignore_ascii_case("strm"))
            .as_deref()
            .and_then(normalize_container_name)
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
        source.name = target.as_deref().and_then(display_media_source_name);

        let source_streams = if source.media_streams.is_empty() {
            streams.to_vec()
        } else {
            normalize_media_streams(std::mem::take(&mut source.media_streams))
        };
        source.media_streams = source_streams;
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
        source.default_subtitle_stream_index = None;
        source.add_api_key_to_direct_stream_url.get_or_insert(false);
        source.has_mixed_protocols.get_or_insert(false);
    }

    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_info_advertises_only_deliverable_subtitle_formats() {
        for (codec, path, expected) in [
            ("ttml", None, None),
            ("sami", None, None),
            ("hdmv_pgs_subtitle", None, None),
            ("mov_text", None, Some("srt")),
            ("webvtt", None, Some("vtt")),
            ("ass", None, Some("ass")),
            ("ttml", Some("original.ttml"), Some("ttml")),
            ("sami", Some("original.smi"), Some("smi")),
            ("srt", Some("original.unknown"), None),
        ] {
            let mut stream = MediaStream {
                codec: Some(codec.into()),
                path: path.map(str::to_owned),
                is_external: path.is_some(),
                supports_external_stream: true,
                ..Default::default()
            };
            configure_subtitle_delivery(&mut stream, "1", "source", "", true);
            assert_eq!(stream.supports_external_stream, expected.is_some());
            assert_eq!(
                stream.delivery_url,
                expected.map(|ext| format!("/Videos/1/source/Subtitles/0/0/Stream.{ext}"))
            );
        }
    }

    #[test]
    fn playback_info_suppresses_embedded_delivery_url_when_extraction_disabled() {
        let mut embedded = MediaStream {
            codec: Some("subrip".into()),
            is_external: false,
            supports_external_stream: true,
            ..Default::default()
        };
        configure_subtitle_delivery(&mut embedded, "1", "source", "tok", false);
        assert!(!embedded.supports_external_stream);
        assert_eq!(embedded.delivery_url, None);
        assert_eq!(
            embedded.delivery_method,
            Some(emby_dto::enums::SubtitleDeliveryMethod::Embed)
        );

        let mut external = MediaStream {
            codec: Some("ass".into()),
            path: Some("/media/movie.zh.ass".into()),
            is_external: true,
            supports_external_stream: false,
            ..Default::default()
        };
        configure_subtitle_delivery(&mut external, "1", "source", "tok", false);
        assert!(external.supports_external_stream);
        assert_eq!(
            external.delivery_url.as_deref(),
            Some("/Videos/1/source/Subtitles/0/0/Stream.ass?api_key=tok")
        );
        assert_eq!(
            external.delivery_method,
            Some(emby_dto::enums::SubtitleDeliveryMethod::External)
        );
    }

    #[test]
    fn embedded_extraction_guard_rejects_clouddrive_mounts_and_302_direct_link_rules() {
        let dl_cfg = emby_app::direct_link::DirectLinkConfig {
            enabled: true,
            resolver_url: "http://127.0.0.1:8097/resolve".into(),
            library_ids: vec![7],
            path_prefixes: vec!["/CloudNAS".into()],
            ..Default::default()
        }
        .sanitized();
        assert!(path_matches_enabled_direct_link(
            &dl_cfg,
            Some(7),
            "/CloudNAS/115/Movie.mkv"
        ));
        assert!(!path_matches_enabled_direct_link(
            &dl_cfg,
            Some(8),
            "/CloudNAS/115/Movie.mkv"
        ));
        assert!(!path_matches_enabled_direct_link(
            &dl_cfg,
            Some(7),
            "/local/Movie.mkv"
        ));

        // Unscoped `WanOnly` 302 rules must NOT treat every local disk path as
        // 302-managed, whereas unscoped `All` or explicitly scoped `WanOnly` does.
        let unscoped_wan = emby_app::direct_link::DirectLinkConfig {
            enabled: true,
            resolver_url: "http://127.0.0.1:8097/resolve".into(),
            network_policy: emby_dto::admin::DirectLinkNetworkPolicy::WanOnly,
            ..Default::default()
        }
        .sanitized();
        assert!(!path_matches_enabled_direct_link(
            &unscoped_wan,
            Some(1),
            "/srv/local/Movie.mkv"
        ));
        let unscoped_all = emby_app::direct_link::DirectLinkConfig {
            network_policy: emby_dto::admin::DirectLinkNetworkPolicy::All,
            ..unscoped_wan
        };
        assert!(path_matches_enabled_direct_link(
            &unscoped_all,
            Some(1),
            "/srv/local/Movie.mkv"
        ));

        assert!(path_matches_clouddrive_prefixes(
            "/media/115/Movie.mkv",
            "/CloudNAS=>/media",
            &[]
        ));
        assert!(path_matches_clouddrive_prefixes(
            "/mnt/cd2/Movie.mkv",
            "",
            &["/mnt/cd2".into()]
        ));
        assert!(!path_matches_clouddrive_prefixes(
            "/srv/local/Movie.mkv",
            "/CloudNAS=>/media",
            &["/mnt/cd2".into()]
        ));
    }

    #[test]
    fn transcoding_url_maps_only_audio_tracks_of_the_selected_source() {
        let query = PlaybackInfoQuery {
            audio_stream_index: Some(0),
            ..Default::default()
        };
        let mut source = MediaSourceInfo {
            default_audio_stream_index: Some(4),
            media_streams: vec![
                MediaStream {
                    stream_type: Some(MediaStreamType::Video),
                    index: 0,
                    ..Default::default()
                },
                MediaStream {
                    stream_type: Some(MediaStreamType::Audio),
                    index: 2,
                    ..Default::default()
                },
                MediaStream {
                    stream_type: Some(MediaStreamType::Audio),
                    index: 4,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let url_for = |source: &MediaSourceInfo| {
            build_transcoding_url(
                "1",
                "device",
                "source",
                "session",
                "",
                &query,
                resolve_audio_stream_index(source, query.audio_stream_index),
                None,
                true,
                true,
            )
        };
        let url = url_for(&source);
        assert!(url.contains("AudioStreamIndex=4"));
        assert!(!url.contains("AudioStreamIndex=0"));
        assert_eq!(resolve_audio_stream_index(&source, Some(2)), Some(2));
        source.default_audio_stream_index = Some(99);
        assert!(url_for(&source).contains("AudioStreamIndex=2"));
        source.media_streams.clear();
        assert!(!url_for(&source).contains("AudioStreamIndex="));

        let disabled_sub_url = build_transcoding_url(
            "1",
            "device",
            "source",
            "session",
            "",
            &PlaybackInfoQuery {
                subtitle_stream_index: Some(-1),
                ..Default::default()
            },
            Some(2),
            Some(-1),
            true,
            true,
        );
        assert!(!disabled_sub_url.contains("SubtitleStreamIndex="));
    }

    #[test]
    fn legacy_playback_info_not_found_message_matches_emby() {
        let message = legacy_playback_info_not_found_message("189809");
        assert_eq!(message, "找不到文件 “/MediaInfo/PlaybackInfo/189809” 。");
        // `str::len` reports UTF-8 bytes. The fixed Chinese prefix and
        // punctuation make this reference response 56 bytes long.
        assert_eq!(message.len(), 56);
    }

    #[test]
    fn media_info_completeness_allows_remote_av_without_size() {
        assert!(media_info_facts_are_complete(false, 1024, true));
        assert!(!media_info_facts_are_complete(false, 0, true));
        assert!(!media_info_facts_are_complete(false, 1024, false));
        assert!(media_info_facts_are_complete(true, 0, true));
        assert!(!media_info_facts_are_complete(true, 0, false));
    }

    #[test]
    fn playback_info_get_ignores_post_only_capability_query_values() {
        let query: PlaybackInfoGetQuery = serde_urlencoded::from_str(
            "MediaSourceId=source&EnableDirectPlay=wat&EnableDirectStream=wat&EnableTranscoding=wat",
        )
        .expect("GET query should ignore post-only capability values");

        assert_eq!(query.media_source_id.as_deref(), Some("source"));
    }

    #[test]
    fn playback_info_post_parses_capability_query_values() {
        let query: PlaybackInfoPostQuery = serde_urlencoded::from_str(
            "MediaSourceId=source&EnableDirectPlay=true&EnableDirectStream=false&EnableTranscoding=true",
        )
        .expect("POST query should parse capability values");
        let query: PlaybackInfoQuery = query.into();

        assert_eq!(query.media_source_id.as_deref(), Some("source"));
        assert_eq!(query.enable_direct_play, Some(true));
        assert_eq!(query.enable_direct_stream, Some(false));
        assert_eq!(query.enable_transcoding, Some(true));
    }

    #[test]
    fn playback_info_post_body_overrides_equivalent_query_values() {
        let mut query = PlaybackInfoQuery {
            user_id: Some("query-user".into()),
            media_source_id: Some("query-source".into()),
            audio_stream_index: Some(1),
            subtitle_stream_index: Some(2),
            ..Default::default()
        };
        query.merge_post_body(PlaybackInfoRequestBody {
            user_id: Some("body-user".into()),
            media_source_id: Some("body-source".into()),
            audio_stream_index: Some(3),
            subtitle_stream_index: Some(4),
            ..Default::default()
        });

        assert_eq!(query.user_id.as_deref(), Some("body-user"));
        assert_eq!(query.media_source_id.as_deref(), Some("body-source"));
        assert!(query.media_source_id_from_body);
        assert_eq!(query.audio_stream_index, Some(3));
        assert_eq!(query.subtitle_stream_index, Some(4));
    }

    #[test]
    fn playback_info_post_accepts_json_numeric_stream_fields() {
        let request: PlaybackInfoRequestBody = serde_json::from_value(json!({
            "StartTimeTicks": 12_345_678_901i64,
            "AudioStreamIndex": 99,
            "SubtitleStreamIndex": "2",
            "MaxStreamingBitrate": "8000000",
            "IsPlayback": true,
        }))
        .expect("numeric PlaybackInfo body should deserialize");

        assert_eq!(request.start_time_ticks, Some(12_345_678_901));
        assert_eq!(request.audio_stream_index, Some(99));
        assert_eq!(request.subtitle_stream_index, Some(2));
        assert_eq!(request.max_streaming_bitrate, Some(8_000_000));
        assert_eq!(request.is_playback, Some(true));
    }

    #[test]
    fn playback_info_post_ignores_non_json_or_malformed_bodies() {
        let headers = HeaderMap::new();
        let (request, body) =
            parse_playback_info_request(&headers, br#"{"MediaSourceId":"source"}"#);
        assert_eq!(request.media_source_id, None);
        assert_eq!(body, Value::Null);

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        let (request, body) =
            parse_playback_info_request(&headers, br#"{"MediaSourceId":"source"}"#);
        assert_eq!(request.media_source_id.as_deref(), Some("source"));
        assert_eq!(body["MediaSourceId"], "source");

        let (request, body) = parse_playback_info_request(&headers, b"{");
        assert_eq!(request.media_source_id, None);
        assert_eq!(body, Value::Null);
    }

    #[test]
    fn playback_info_post_treats_empty_numeric_strings_as_missing() {
        let request: PlaybackInfoRequestBody = serde_json::from_value(json!({
            "AudioStreamIndex": "",
            "SubtitleStreamIndex": null,
        }))
        .expect("empty optional stream values should deserialize");

        assert_eq!(request.audio_stream_index, None);
        assert_eq!(request.subtitle_stream_index, None);
        assert_eq!(request.max_streaming_bitrate, None);
    }

    #[test]
    fn live_stream_id_requires_a_non_empty_query_value() {
        for query in [None, Some("LiveStreamId="), Some("other=value")] {
            let error = require_live_stream_id(query).expect_err("missing ID must fail");
            match error {
                AppError::PlainText { status, message } => {
                    assert_eq!(status, StatusCode::BAD_REQUEST);
                    assert_eq!(message, "Value cannot be null. (Parameter 'id')");
                }
                other => panic!("expected plain-text error, got {other:?}"),
            }
        }
        assert!(require_live_stream_id(Some("livestreamid=unknown")).is_ok());
    }

    #[test]
    fn bitrate_test_size_matches_emby_query_parsing() {
        assert_eq!(parse_bitrate_test_size(None).unwrap(), 102_400);
        assert_eq!(parse_bitrate_test_size(Some("Size=")).unwrap(), 102_400);
        assert_eq!(parse_bitrate_test_size(Some("size=13")).unwrap(), 13);

        let negative = parse_bitrate_test_size(Some("Size=-1")).unwrap_err();
        match negative {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Arithmetic operation resulted in an overflow.");
            }
            other => panic!("expected plain-text error, got {other:?}"),
        }

        let malformed = parse_bitrate_test_size(Some("Size=13&size=99")).unwrap_err();
        match malformed {
            AppError::PlainText { status, message } => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    message,
                    "The input string '13,99' was not in a correct format."
                );
            }
            other => panic!("expected plain-text error, got {other:?}"),
        }
    }
}
