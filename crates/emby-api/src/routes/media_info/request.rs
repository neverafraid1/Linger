use super::*;
use serde::{Deserialize, Deserializer, de::Error as _};

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlaybackInfoGetQuery {
    pub(super) user_id: Option<String>,
    pub(super) media_source_id: Option<String>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(super) start_time_ticks: Option<i64>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) audio_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i32_as_none")]
    pub(super) subtitle_stream_index: Option<i32>,
    #[serde(deserialize_with = "crate::query::empty_i64_as_none")]
    pub(super) max_streaming_bitrate: Option<i64>,
    #[serde(deserialize_with = "empty_bool_as_none")]
    pub(super) is_playback: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlaybackInfoPostQuery {
    #[serde(flatten)]
    pub(super) query: PlaybackInfoGetQuery,
    pub(super) enable_direct_play: Option<bool>,
    pub(super) enable_direct_stream: Option<bool>,
    pub(super) enable_transcoding: Option<bool>,
}

#[derive(Debug, Default)]
pub(super) struct PlaybackInfoQuery {
    pub(super) user_id: Option<String>,
    pub(super) media_source_id: Option<String>,
    pub(super) media_source_id_from_body: bool,
    pub(super) start_time_ticks: Option<i64>,
    pub(super) audio_stream_index: Option<i32>,
    pub(super) subtitle_stream_index: Option<i32>,
    pub(super) max_streaming_bitrate: Option<i64>,
    pub(super) is_playback: Option<bool>,
    pub(super) enable_direct_play: Option<bool>,
    pub(super) enable_direct_stream: Option<bool>,
    pub(super) enable_transcoding: Option<bool>,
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
pub(super) struct PlaybackDeviceProfile {
    #[serde(default, deserialize_with = "json_i64_or_string")]
    max_streaming_bitrate: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlaybackInfoRequestBody {
    pub(super) user_id: Option<String>,
    pub(super) media_source_id: Option<String>,
    #[serde(default, deserialize_with = "json_i64_or_string")]
    pub(super) start_time_ticks: Option<i64>,
    #[serde(default, deserialize_with = "json_i32_or_string")]
    pub(super) audio_stream_index: Option<i32>,
    #[serde(default, deserialize_with = "json_i32_or_string")]
    pub(super) subtitle_stream_index: Option<i32>,
    #[serde(default, deserialize_with = "json_i64_or_string")]
    pub(super) max_streaming_bitrate: Option<i64>,
    #[serde(default, deserialize_with = "json_bool_or_string")]
    pub(super) is_playback: Option<bool>,
    pub(super) enable_direct_play: Option<bool>,
    pub(super) enable_direct_stream: Option<bool>,
    pub(super) enable_transcoding: Option<bool>,
    pub(super) device_profile: Option<PlaybackDeviceProfile>,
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
    pub(super) fn merge_post_body(&mut self, request: PlaybackInfoRequestBody) {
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

pub(super) async fn get_playback_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Path(id): Path<String>,
    Query(q): Query<PlaybackInfoGetQuery>,
) -> AppResult<impl IntoResponse> {
    let item_id =
        parse_media_id(&id).ok_or_else(|| AppError::ValidationError("Invalid item ID".into()))?;
    build_playback_info_inner(&state, &auth, &id, item_id, q.into()).await
}

pub(super) async fn get_playback_info_post(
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

pub(super) fn parse_playback_info_request(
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
