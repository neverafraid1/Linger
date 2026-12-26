//! FfmpegOptionsService + CodecParameterService + ToneMapOptionsService + EncodingInfoService route handlers.

mod codec_parameters;
mod editor;
mod ffmpeg_options;
mod inventory;
mod subtitle_options;
mod tone_mapping;

pub(super) use codec_parameters::*;
use editor::*;
use ffmpeg_options::*;
use inventory::*;
use subtitle_options::*;
use tone_mapping::*;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_media::process::media_command;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::middleware::auth::AuthenticatedUser;
use crate::routes::access::require_admin;
use crate::state::ApiState;

pub fn router() -> Router<ApiState> {
    Router::new()
        .route(
            "/Encoding/FfmpegOptions",
            get(get_ffmpeg_options).post(update_ffmpeg_options),
        )
        .route(
            "/Encoding/CodecParameters",
            get(get_codec_parameters).post(update_codec_parameters),
        )
        .route("/Encoding/ToneMapOptions", get(get_tone_map_options))
        .route(
            "/Encoding/FullToneMapOptions",
            get(get_full_tone_map_options).post(update_tone_map_options),
        )
        .route(
            "/Encoding/PublicToneMapOptions",
            get(get_public_tone_map_options).post(update_tone_map_options),
        )
        .route(
            "/Encoding/SubtitleOptions",
            get(get_subtitle_options).post(update_subtitle_options),
        )
        .route(
            "/Encoding/CodecInformation/Video",
            get(get_video_codec_info),
        )
        .route(
            "/Encoding/CodecConfiguration/Defaults",
            get(get_default_codec_config),
        )
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct CodecParametersQuery {
    codec_id: Option<String>,
    parameter_context: Option<String>,
}

struct CodecParameterDefinition {
    codec_id: &'static str,
    setting_key: &'static str,
    type_name: &'static str,
    display_name: &'static str,
    defaults: SoftwareEncoderSettings,
    supported_presets: &'static [&'static str],
    supported_profiles: &'static [&'static str],
}

const MIN_CRF: u8 = 1;
const MAX_CRF: u8 = 51;
const MAX_ENCODER_THREADS: u16 = 16;
const AVC_PROFILES: &[&str] = &[
    "AvcProfileBaseline",
    "AvcProfileMain",
    "AvcProfileHigh",
    "AvcProfileHigh10",
    "AvcProfileHigh422",
    "AvcProfileHigh444",
];
const X265_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct SoftwareEncoderSettings {
    preset: String,
    constant_rate_factor: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    use_abr_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_count: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    x264_options: Option<String>,
}

impl SoftwareEncoderSettings {
    pub(super) fn apply_to(self, params: &mut emby_media::command::TranscodeParams) {
        params.video_preset = Some(self.preset);
        params.video_constant_rate_factor = Some(self.constant_rate_factor);
        params.video_use_abr_mode = self.use_abr_mode;
        params.video_thread_count = self.thread_count;
        params.video_profile_limit = self.profile_limit;
        params.video_x264_options = self.x264_options;
    }

    fn editor_object(&self) -> Value {
        let mut object = json!(self);
        object["SupportedPresets"] = json!([]);
        object["SupportedProfiles"] = json!([]);
        object["FeatureRequiresPremiere"] = json!(false);
        object["IsNewItem"] = json!(false);
        object
    }
}

#[derive(Clone, Copy)]
enum ParameterOrigin {
    Saved,
    Update,
}

impl CodecParameterDefinition {
    fn resolve(
        &self,
        fields: &serde_json::Map<String, Value>,
        origin: ParameterOrigin,
    ) -> AppResult<SoftwareEncoderSettings> {
        let mut settings = self.defaults.clone();
        for (field, value) in fields {
            if let Err(error) = self.apply_parameter(&mut settings, field, value) {
                match origin {
                    ParameterOrigin::Update => return Err(error),
                    ParameterOrigin::Saved => {
                        tracing::warn!(
                            setting_key = self.setting_key,
                            %error,
                            "Ignoring invalid saved codec parameter"
                        );
                    }
                }
            }
        }
        Ok(settings)
    }

    fn apply_parameter(
        &self,
        settings: &mut SoftwareEncoderSettings,
        field: &str,
        value: &Value,
    ) -> AppResult<()> {
        let invalid = || AppError::ValidationError(format!("Invalid codec parameter: {field}"));
        let x264 = self.defaults.x264_options.is_some();
        match field {
            // Nullable editor controls revert to the codec default when cleared.
            "ConstantRateFactor" | "ThreadCount" | "ProfileLimit" | "X264Options"
                if value.is_null() => {}
            "Preset" => {
                let preset = value
                    .as_str()
                    .filter(|name| self.supported_presets.contains(name))
                    .ok_or_else(invalid)?;
                settings.preset = preset.to_owned();
            }
            "ConstantRateFactor" => {
                let crf = value
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .filter(|n| (MIN_CRF..=MAX_CRF).contains(n))
                    .ok_or_else(invalid)?;
                settings.constant_rate_factor = crf;
            }
            "ThreadCount" => {
                let threads = value
                    .as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| *n <= MAX_ENCODER_THREADS)
                    .ok_or_else(invalid)?;
                settings.thread_count = Some(threads);
            }
            "ProfileLimit" => {
                let profile = value
                    .as_str()
                    .filter(|name| name.is_empty() || self.supported_profiles.contains(name))
                    .ok_or_else(invalid)?;
                settings.profile_limit = (!profile.is_empty()).then(|| profile.to_owned());
            }
            "UseAbrMode" if x264 => {
                settings.use_abr_mode = Some(value.as_bool().ok_or_else(invalid)?);
            }
            "X264Options" if x264 => {
                let options = value
                    .as_str()
                    .filter(|s| !s.contains('\0'))
                    .ok_or_else(invalid)?;
                settings.x264_options = Some(options.to_owned());
            }
            // Clients post editor metadata alongside the editable fields.
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
