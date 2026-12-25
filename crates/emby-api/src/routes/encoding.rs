//! FfmpegOptionsService + CodecParameterService + ToneMapOptionsService + EncodingInfoService route handlers.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use emby_core::error::{AppError, AppResult};
use emby_media::process::force_direct_media_network;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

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

async fn get_ffmpeg_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let original_encoder_path = state.config.ffmpeg_path.display().to_string();
    let original_probe_path = state.config.ffprobe_path.display().to_string();
    let is_linux = cfg!(target_os = "linux");
    let is_windows = cfg!(target_os = "windows");
    let defaults = ffmpeg_options_defaults();
    let mut options = defaults.clone();
    options["IsLinux"] = json!(is_linux);
    options["IsWindows"] = json!(is_windows);
    options["EncoderPath"] = json!(original_encoder_path);
    options["ProbePath"] = json!(original_probe_path);
    options["DetectPath"] = json!("");
    options["OriginalEncoderPath"] = json!(original_encoder_path);
    options["OriginalProbePath"] = json!(original_probe_path);
    options["OriginalDetectPath"] = json!("");
    options["UseCustomEncoderPath"] = json!(false);
    options["UseCustomProbePath"] = json!(false);
    options["UseCustomDetectPath"] = json!(false);
    options["LinuxVariables"] = ffmpeg_linux_variables_defaults();

    Ok(Json(edit_object_container(
        "FfmpegConfiguration",
        options,
        defaults,
        ffmpeg_editor_root(),
    )))
}

async fn update_ffmpeg_options(
    State(_state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    if body.is_empty() {
        return Err(codec_not_found_error());
    }
    let _object = parse_encoding_json_object(&body, "FfmpegConfiguration")?;

    // Paths and process environment are supplied exclusively by the container image.
    // Accept the Emby-compatible payload, but never persist deployment overrides.
    Ok(StatusCode::NO_CONTENT)
}

fn encoding_caption(caption: &str) -> Value {
    json!({
        "Caption": caption,
        "IsVisible": true,
        "CanHideInCompactView": false
    })
}

fn ffmpeg_linux_variables_defaults() -> Value {
    json!({
        "Caption1": encoding_caption("LD_LIBRARY_PATH"),
        "UseCustomLdLibraryPath": false,
        "OriginalLdLibraryPath": std::env::var("LD_LIBRARY_PATH").unwrap_or_default(),
        "Caption2": encoding_caption("LIBVA_DRIVERS_PATH"),
        "UseCustomLibVaDriversPath": false,
        "OriginalLibVaDriversPath": std::env::var("LIBVA_DRIVERS_PATH").unwrap_or_default(),
        "Caption3": encoding_caption("LIBVA_DRIVER_NAME"),
        "UseCustomLibVaDriverName": false,
        "CustomLibVaDriverName": "iHD",
        "Caption4": encoding_caption("OCL_ICD_VENDORS"),
        "UseCustomOclIcdVendors": false,
        "OriginalOclIcdVendors": std::env::var("OCL_ICD_VENDORS").unwrap_or_default(),
        "EditorTitle": "Linux Variables",
        "FeatureRequiresPremiere": false,
        "IsNewItem": false
    })
}

fn ffmpeg_options_defaults() -> Value {
    json!({
        "IsLinux": false,
        "IsWindows": false,
        "Warning": {
            "Status": "Info",
            "Caption": "FFmpeg",
            "StatusText": "",
            "CanHideInCompactView": false
        },
        "Caption1": encoding_caption("FFMPEG"),
        "UseCustomEncoderPath": false,
        "Caption2": encoding_caption("FFPROBE"),
        "UseCustomProbePath": false,
        "Caption3": encoding_caption("FFDETECT"),
        "UseCustomDetectPath": false,
        "EnvironmentVariables": [],
        "CodecsCaption": encoding_caption("Codec Visibility"),
        "ShowD3D9CodecVariants": false,
        "EditorTitle": "FFmpeg Options",
        "LinuxVariables": ffmpeg_linux_variables_defaults(),
        "FeatureRequiresPremiere": false,
        "IsNewItem": false
    })
}

fn ffmpeg_editor_root() -> Value {
    json!({
        "PropertyConditions": [
            {"AffectedPropertyId":"CustomEncoderPath","ConditionType":"Visible","TargetPropertyId":"UseCustomEncoderPath","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"OriginalEncoderPath","ConditionType":"Visible","TargetPropertyId":"UseCustomEncoderPath","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"CustomProbePath","ConditionType":"Visible","TargetPropertyId":"UseCustomProbePath","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"OriginalProbePath","ConditionType":"Visible","TargetPropertyId":"UseCustomProbePath","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"CustomDetectPath","ConditionType":"Visible","TargetPropertyId":"UseCustomDetectPath","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"OriginalDetectPath","ConditionType":"Visible","TargetPropertyId":"UseCustomDetectPath","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"CodecsCaption","ConditionType":"Visible","TargetPropertyId":"IsWindows","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"ShowD3D9CodecVariants","ConditionType":"Visible","TargetPropertyId":"IsWindows","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"LinuxVariables.CustomLdLibraryPath","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLdLibraryPath","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"LinuxVariables.OriginalLdLibraryPath","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLdLibraryPath","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"LinuxVariables.CustomLibVaDriversPath","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLibVaDriversPath","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"LinuxVariables.OriginalLibVaDriversPath","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLibVaDriversPath","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"LinuxVariables.CustomLibVaDriverName","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLibVaDriverName","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"LinuxVariables.OriginalLibVaDriverName","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomLibVaDriverName","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"LinuxVariables.CustomOclIcdVendors","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomOclIcdVendors","SimpleCondition":"IsTrue"},
            {"AffectedPropertyId":"LinuxVariables.OriginalOclIcdVendors","ConditionType":"Visible","TargetPropertyId":"LinuxVariables.UseCustomOclIcdVendors","SimpleCondition":"IsFalse"},
            {"AffectedPropertyId":"LinuxVariables","ConditionType":"Visible","TargetPropertyId":"IsLinux","SimpleCondition":"IsTrue"}
        ],
        "PostbackActions": [],
        "EditorItems": [
            ffmpeg_status_editor_item(),
            ffmpeg_caption_editor_item("Caption1", "Caption1"),
            ffmpeg_boolean_editor_item("UseCustomEncoderPath", "Use custom ffmpeg path"),
            ffmpeg_path_editor_item("CustomEncoderPath", "Custom ffmpeg path"),
            ffmpeg_readonly_editor_item("OriginalEncoderPath", "ffmpeg path"),
            ffmpeg_caption_editor_item("Caption2", "Caption2"),
            ffmpeg_boolean_editor_item("UseCustomProbePath", "Use custom ffprobe path"),
            ffmpeg_path_editor_item("CustomProbePath", "Custom ffprobe path"),
            ffmpeg_readonly_editor_item("OriginalProbePath", "ffprobe path"),
            ffmpeg_caption_editor_item("Caption3", "Caption3"),
            ffmpeg_boolean_editor_item("UseCustomDetectPath", "Use custom ffdetect path"),
            ffmpeg_path_editor_item("CustomDetectPath", "Custom ffdetect path"),
            ffmpeg_readonly_editor_item("OriginalDetectPath", "ffdetect path"),
            ffmpeg_caption_editor_item("CodecsCaption", "Codecs Caption"),
            ffmpeg_editor_item("Boolean", "ShowD3D9CodecVariants", "Show D3D9 Codec Variants", false, "Some codec variants are not shown by default. If you have an old CPU or GPU which doesn't support D3D11, you could try to activate this to show those older codec versions."),
            ffmpeg_linux_variables_editor_item()
        ],
        "EditorType": "Group",
        "Name": "ROOT",
        "Id": "ROOT",
        "AllowEmpty": false,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": "FFmpeg Options",
        "FeatureRequiresPremiere": false
    })
}

fn ffmpeg_status_editor_item() -> Value {
    ffmpeg_editor_item("StatusItem", "Warning", "Warning", true, "")
}

fn ffmpeg_caption_editor_item(name: &str, display_name: &str) -> Value {
    ffmpeg_editor_item("CaptionItem", name, display_name, true, "")
}

fn ffmpeg_boolean_editor_item(name: &str, display_name: &str) -> Value {
    ffmpeg_editor_item("Boolean", name, display_name, false, "")
}

fn ffmpeg_path_editor_item(name: &str, display_name: &str) -> Value {
    ffmpeg_editor_item("FilePath", name, display_name, true, "")
}

fn ffmpeg_readonly_editor_item(name: &str, display_name: &str) -> Value {
    json!({
        "MultiLine": false,
        "IsPassword": false,
        "EditorType": "Text",
        "Name": name,
        "Id": name,
        "AllowEmpty": true,
        "IsReadOnly": true,
        "IsAdvanced": false,
        "DisplayName": display_name,
        "Description": "",
        "FeatureRequiresPremiere": false
    })
}

fn ffmpeg_editor_item(
    editor_type: &str,
    name: &str,
    display_name: &str,
    allow_empty: bool,
    description: &str,
) -> Value {
    json!({
        "EditorType": editor_type,
        "Name": name,
        "Id": name,
        "AllowEmpty": allow_empty,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": display_name,
        "Description": description,
        "FeatureRequiresPremiere": false
    })
}

fn ffmpeg_linux_variables_editor_item() -> Value {
    json!({
        "EditorItems": [
            {"EditorType":"CaptionItem","Name":"Caption1","Id":"LinuxVariables.Caption1","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Caption1","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"AllowEmpty":false,"EditorType":"Boolean","Name":"UseCustomLdLibraryPath","Id":"LinuxVariables.UseCustomLdLibraryPath","IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Use custom LD_LIBRARY_PATH","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EditorType":"FolderPath","Name":"CustomLdLibraryPath","Id":"LinuxVariables.CustomLdLibraryPath","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Custom Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"MultiLine":false,"IsPassword":false,"EditorType":"Text","Name":"OriginalLdLibraryPath","Id":"LinuxVariables.OriginalLdLibraryPath","AllowEmpty":true,"IsReadOnly":true,"IsAdvanced":false,"DisplayName":"Default Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EditorType":"CaptionItem","Name":"Caption2","Id":"LinuxVariables.Caption2","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Caption2","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"AllowEmpty":false,"EditorType":"Boolean","Name":"UseCustomLibVaDriversPath","Id":"LinuxVariables.UseCustomLibVaDriversPath","IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Use custom LIBVA_DRIVERS_PATH","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EditorType":"FolderPath","Name":"CustomLibVaDriversPath","Id":"LinuxVariables.CustomLibVaDriversPath","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Custom Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"MultiLine":false,"IsPassword":false,"EditorType":"Text","Name":"OriginalLibVaDriversPath","Id":"LinuxVariables.OriginalLibVaDriversPath","AllowEmpty":true,"IsReadOnly":true,"IsAdvanced":false,"DisplayName":"Default Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EditorType":"CaptionItem","Name":"Caption3","Id":"LinuxVariables.Caption3","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Caption3","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"AllowEmpty":false,"EditorType":"Boolean","Name":"UseCustomLibVaDriverName","Id":"LinuxVariables.UseCustomLibVaDriverName","IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Use custom LIBVA_DRIVER_NAME","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EmptyItemTitle":"","ShowAsRadio":false,"SelectOptions":[{"Value":"iHD","Name":"iHD - Intel Media Driver","IsEnabled":true},{"Value":"i965","Name":"i965 - Intel VA Driver","IsEnabled":true},{"Value":"radeonsi","Name":"radeonsi - AMD AMDGPU Driver","IsEnabled":true},{"Value":"fglrx","Name":"fglrx - AMD Catalyst Driver","IsEnabled":true}],"MultiLine":false,"EditorType":"SelectSingle","Name":"CustomLibVaDriverName","Id":"LinuxVariables.CustomLibVaDriverName","AllowEmpty":false,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Custom Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"MultiLine":false,"IsPassword":false,"EditorType":"Text","Name":"OriginalLibVaDriverName","Id":"LinuxVariables.OriginalLibVaDriverName","AllowEmpty":true,"IsReadOnly":true,"IsAdvanced":false,"DisplayName":"Default Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"EditorType":"CaptionItem","Name":"Caption4","Id":"LinuxVariables.Caption4","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Caption4","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"AllowEmpty":false,"EditorType":"Boolean","Name":"UseCustomOclIcdVendors","Id":"LinuxVariables.UseCustomOclIcdVendors","IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Use custom OCL_ICD_VENDORS","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"MultiLine":false,"IsPassword":false,"EditorType":"Text","Name":"CustomOclIcdVendors","Id":"LinuxVariables.CustomOclIcdVendors","AllowEmpty":true,"IsReadOnly":false,"IsAdvanced":false,"DisplayName":"Custom Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"},
            {"MultiLine":false,"IsPassword":false,"EditorType":"Text","Name":"OriginalOclIcdVendors","Id":"LinuxVariables.OriginalOclIcdVendors","AllowEmpty":true,"IsReadOnly":true,"IsAdvanced":false,"DisplayName":"Default Value","Description":"","FeatureRequiresPremiere":false,"ParentId":"LinuxVariables"}
        ],
        "EditorType": "Group",
        "Name": "LinuxVariables",
        "Id": "LinuxVariables",
        "AllowEmpty": true,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": "Linux Environment Variables",
        "Description": "",
        "FeatureRequiresPremiere": false
    })
}

async fn get_codec_parameters(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<CodecParametersQuery>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let definition = resolve_codec_parameter_definition(&state, &query).await?;
    let mut object = saved_codec_parameters(&state, &definition)
        .await?
        .editor_object();
    object["SupportedPresets"] = json!(definition.supported_presets);
    object["SupportedProfiles"] = json!(definition.supported_profiles);
    object["EditorTitle"] = json!(definition.display_name);
    let default_object = definition.defaults.editor_object();
    let editor_root = codec_parameter_editor_root(&definition);
    Ok(Json(edit_object_container(
        definition.type_name,
        object,
        default_object,
        editor_root,
    )))
}

async fn update_codec_parameters(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<CodecParametersQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let definition = resolve_codec_parameter_definition(&state, &query).await?;
    save_codec_parameters(&state, &auth, &definition, &body).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_tone_map_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let defaults = tone_map_options_defaults();
    let options = saved_encoding_options(&state, "encoding_tone_map_options", &defaults).await?;
    Ok(Json(tone_map_options_with_visibility(
        options,
        &tone_map_visibility(),
    )))
}

async fn get_full_tone_map_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    tone_map_options_container(&state).await
}

async fn get_public_tone_map_options(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    tone_map_options_container(&state).await
}

async fn update_tone_map_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let defaults = tone_map_options_defaults();
    save_encoding_options(
        &state,
        &auth,
        "encoding_tone_map_options",
        &defaults,
        "ToneMapOptions",
        "toneMapOptions",
        &body,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_subtitle_options(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    let defaults = subtitle_options_defaults();
    let mut options =
        saved_encoding_options(&state, "encoding_subtitle_options", &defaults).await?;
    options = subtitle_options_with_capabilities(options);
    Ok(Json(edit_object_container(
        "SubtitleOptions",
        options,
        defaults,
        editor_root("SubtitleOptions", "Subtitles"),
    )))
}

fn subtitle_options_defaults() -> Value {
    json!({
        "AllowAssToText": false,
        "CensorCcWarning": subtitle_warning(
            "CensorCcWarning",
            "Profanity filter: disable closed-caption client decoding",
            "Use closed-caption server decoding for complete profanity filtering."
        ),
        "CensorOcrWarning": subtitle_warning(
            "CensorOcrWarning",
            "Profanity filter: use with subtitle OCR",
            "Configure subtitle OCR before filtering image subtitles."
        ),
        "EditorDescription": "Text subtitle settings also apply to OCR-converted image subtitles.",
        "EditorTitle": "Text Subtitles",
        "FeatureRequiresPremiere": false,
        "HighFramerateSubtitleBurnIn": false,
        "IsNewItem": false,
        "SubtitleOptionsAppearance": {
            "FeatureRequiresPremiere": false,
            "IsNewItem": false,
            "OverrideStyle": false,
            "StripAnimations": false,
            "StripInlineStyles": false,
            "StyleOverrideOptions": {
                "FeatureRequiresPremiere": false,
                "FontOverrideMode": "NoOverride",
                "IsNewItem": false
            }
        },
        "SubtitleOptionsClosedCaptions": {
            "DisableClientDecoding": false,
            "DisableRealtimeMode": false,
            "FeatureRequiresPremiere": false,
            "IsNewItem": false,
            "UseClassicDisplayStyle": false
        },
        "SubtitleOptionsContent": {
            "EnableCensoring": false,
            "EnableSpeakerName": false,
            "EnableTextMod1": false,
            "EnableTextMod2": false,
            "FeatureRequiresPremiere": false,
            "IsNewItem": false,
            "LabelCensor": encoding_caption("Profanity filter"),
            "LabelSpeakerName": encoding_caption("Display speaker names"),
            "LabelTextMod1": encoding_caption("Text modification"),
            "LabelTextMod2": encoding_caption(" "),
            "OptionsCensor": {
                "CensorChar": "*",
                "CensorMode": "KeepFirstLast",
                "CensorSource": "BuiltIn",
                "FeatureRequiresPremiere": false,
                "IsNewItem": false
            },
            "OptionsTextMod1": {
                "FeatureRequiresPremiere": false,
                "IsNewItem": false,
                "TextModMode": "ToUpper"
            },
            "OptionsTextMod2": {
                "FeatureRequiresPremiere": false,
                "IsNewItem": false,
                "TextModMode": "ToUpper"
            },
            "SpeakerPrefixMode": "SquareBrackets"
        },
        "SubtitleOptionsOcr": {
            "Conditions": "OnlySelectedAndKnownLanguages",
            "EnableOcrConversion": false,
            "FeatureRequiresPremiere": false,
            "FontSizeFactor": 100,
            "IsNewItem": false,
            "OcrFeatures": subtitle_ocr_features(),
            "OcrMode": "Default",
            "SelectedOcrFeatures": "Halign,Valign,Bold,Italic,Underline,Font,Fontsize,Color,Outlinecolor"
        }
    })
}

fn subtitle_warning(name: &str, caption: &str, status_text: &str) -> Value {
    let mut warning = serde_json::Map::new();
    warning.insert(
        name.to_string(),
        json!({
            "CanHideInCompactView": false,
            "Caption": caption,
            "Status": "Warning",
            "StatusText": status_text
        }),
    );
    warning.insert("FeatureRequiresPremiere".to_string(), json!(false));
    warning.insert("IsNewItem".to_string(), json!(false));
    Value::Object(warning)
}

fn subtitle_ocr_features() -> Value {
    json!([
        {"IsEnabled": true, "Name": "Horizontal alignment", "Value": "Halign"},
        {"IsEnabled": true, "Name": "Vertical alignment", "Value": "Valign"},
        {"IsEnabled": true, "Name": "Bold", "Value": "Bold"},
        {"IsEnabled": true, "Name": "Italic", "Value": "Italic"},
        {"IsEnabled": true, "Name": "Underline", "Value": "Underline"},
        {"IsEnabled": true, "Name": "Font name", "Value": "Font"},
        {"IsEnabled": true, "Name": "Font size", "Value": "Fontsize"},
        {"IsEnabled": true, "Name": "Font color", "Value": "Color"},
        {"IsEnabled": true, "Name": "Outline color", "Value": "Outlinecolor"}
    ])
}

fn subtitle_options_with_capabilities(mut options: Value) -> Value {
    options["OptionsVisibility"] = json!({
        "IsCloseCaptionSplitAvailable": false,
        "IsStyleModificationAvailable": false,
        "IsSubtitleOcrAvailable": false,
        "IsTextModificationAvailable": false,
        "ShowAdvanced": false
    });
    options["SubtitleOptionsOcr"]["OcrModels"] = json!([]);
    options
}

async fn update_subtitle_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let defaults = subtitle_options_defaults();
    save_encoding_options(
        &state,
        &auth,
        "encoding_subtitle_options",
        &defaults,
        "SubtitleOptions",
        "subtitleOptions",
        &body,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_video_codec_info(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    let codecs = video_codec_info(&state).await;
    Ok(Json(Value::Array(codecs)))
}

async fn get_default_codec_config(
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    // Linlang currently has no independently configured hardware codec defaults.
    // Returning an empty configuration is more accurate than claiming a generic
    // H.264 default that the transcoder does not actually apply.
    Ok(Json(json!([])))
}

fn edit_object_container(
    type_name: &str,
    object: Value,
    default_object: Value,
    editor_root: Value,
) -> Value {
    json!({
        "Object": object,
        "DefaultObject": default_object,
        "TypeName": type_name,
        "EditorRoot": editor_root,
    })
}

fn editor_root(id: &str, display_name: &str) -> Value {
    json!({
        "AllowEmpty": false,
        "Description": "",
        "DisplayName": display_name,
        "EditorItems": [],
        "EditorType": "Group",
        "FeatureRequiresPremiere": false,
        "Id": id,
        "IsAdvanced": false,
        "IsReadOnly": true,
        "Name": id,
        "PostbackActions": [],
        "PropertyConditions": []
    })
}

fn tone_map_visibility() -> Value {
    json!({
        "ShowAdvanced": false,
        "IsSoftwareToneMappingAvailable": false,
        "IsAnyHardwareToneMappingAvailable": false,
        "ShowNvidiaOptions": false,
        "ShowQuickSyncOptions": false,
        "ShowVaapiOptions": false,
        "IsOpenClAvailable": false,
        "IsOpenClSuperTAvailable": false,
        "IsVaapiNativeAvailable": false,
        "IsQuickSyncNativeAvailable": false,
        "OperatingSystem": operating_system(),
    })
}

fn operating_system() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "macos") {
        "OSX"
    } else if cfg!(target_os = "android") {
        "Android"
    } else {
        "BSD"
    }
}

async fn tone_map_options_container(state: &ApiState) -> AppResult<Json<Value>> {
    let visibility = tone_map_visibility();
    let defaults = tone_map_options_defaults();
    let options = tone_map_options_with_visibility(
        saved_encoding_options(state, "encoding_tone_map_options", &defaults).await?,
        &visibility,
    );
    Ok(Json(edit_object_container(
        "ToneMapOptions",
        options,
        defaults,
        editor_root("ToneMapOptions", "Tone Mapping"),
    )))
}

fn tone_map_options_defaults() -> Value {
    json!({
        "EditorDescription": "Tone mapping preserves HDR color when transcoding to SDR.",
        "EditorTitle": "Tone Mapping",
        "EnableHardwareToneMapping": false,
        "EnableSoftwareToneMapping": false,
        "FeatureRequiresPremiere": false,
        "HardwareToneMapOptions": {
            "FeatureRequiresPremiere": false,
            "IsNewItem": false,
            "NvidiaToneMapOptions": {
                "EditorDescription": "Nvidia tone mapping uses a CUDA kernel.",
                "EditorTitle": "Nvidia CUDA Tone Mapping",
                "FeatureRequiresPremiere": false,
                "IsNewItem": false,
                "NvidiaToneMapAlgorithm": "Hable"
            },
            "QuickSyncToneMapOptions": {
                "EditorDescription": "QuickSync tone mapping can use native VAAPI or OpenCL.",
                "EditorTitle": "QuickSync Tone Mapping",
                "FeatureRequiresPremiere": false,
                "IsNewItem": false,
                "QuickSyncOpenClToneMapOptions": {
                    "FeatureRequiresPremiere": false,
                    "IsNewItem": false,
                    "OpenClToneMapAlgorithm": "Hable"
                },
                "QuickSyncToneMapVariant": "None",
                "SupportedVariants": ["None", "ExtraT"]
            },
            "VaapiToneMapOptions": {
                "EditorDescription": "VAAPI tone mapping can use native VAAPI or OpenCL.",
                "EditorTitle": "VAAPI Tone Mapping",
                "FeatureRequiresPremiere": false,
                "IsNewItem": false,
                "SupportedVariants": ["None", "ExtraT", "Native"],
                "VaapiNativeLabel": {
                    "CanHideInCompactView": false,
                    "IsVisible": true,
                    "Text": "Native VAAPI tone mapping has no configurable options."
                },
                "VaapiOpenClToneMapOptions": {
                    "FeatureRequiresPremiere": false,
                    "IsNewItem": false,
                    "OpenClToneMapAlgorithm": "Hable"
                },
                "VaapiToneMapVariant": "None"
            }
        },
        "IsNewItem": false,
        "SoftwareToneMapOptions": {
            "EditorDescription": "Software tone mapping is CPU intensive.",
            "EditorTitle": "Software Tone Mapping",
            "FeatureRequiresPremiere": false,
            "IsNewItem": false,
            "SoftwareToneMapAlgorithm": "Hable",
            "ToneMapSizeLimit": "None"
        }
    })
}

fn tone_map_options_with_visibility(mut options: Value, visibility: &Value) -> Value {
    attach_options_visibility(&mut options, visibility);
    if let Some(hardware) = options.get_mut("HardwareToneMapOptions") {
        attach_options_visibility(hardware, visibility);
        if let Some(nvidia) = hardware.get_mut("NvidiaToneMapOptions") {
            attach_options_visibility(nvidia, visibility);
        }
        if let Some(quick_sync) = hardware.get_mut("QuickSyncToneMapOptions") {
            attach_options_visibility(quick_sync, visibility);
            if let Some(opencl) = quick_sync.get_mut("QuickSyncOpenClToneMapOptions") {
                attach_options_visibility(opencl, visibility);
            }
        }
        if let Some(vaapi) = hardware.get_mut("VaapiToneMapOptions") {
            attach_options_visibility(vaapi, visibility);
            if let Some(opencl) = vaapi.get_mut("VaapiOpenClToneMapOptions") {
                attach_options_visibility(opencl, visibility);
            }
        }
    }
    if let Some(software) = options.get_mut("SoftwareToneMapOptions") {
        attach_options_visibility(software, visibility);
    }
    options
}

fn attach_options_visibility(object: &mut Value, visibility: &Value) {
    if let Some(fields) = object.as_object_mut() {
        fields.insert("OptionsVisibility".to_string(), visibility.clone());
    }
}

async fn saved_encoding_options(
    state: &ApiState,
    setting_key: &str,
    defaults: &Value,
) -> AppResult<Value> {
    let mut effective = defaults.clone();
    let Some(saved) = emby_db::repo::settings::get(&state.db, setting_key).await? else {
        return Ok(effective);
    };
    let saved = match serde_json::from_str::<Value>(&saved) {
        Ok(saved) => saved,
        Err(error) => {
            tracing::warn!(
                setting_key,
                %error,
                "Ignoring malformed saved encoding options JSON; falling back to defaults"
            );
            return Ok(effective);
        }
    };
    merge_saved_encoding_options(&mut effective, &saved);
    Ok(effective)
}

/// Keep configuration migrations forward-compatible: earlier Linlang releases
/// persisted partial editor objects, while Emby returns every nested default.
/// Only fields already present in the current default schema are restored.
fn merge_saved_encoding_options(defaults: &mut Value, saved: &Value) {
    let (Some(default_fields), Some(saved_fields)) = (defaults.as_object_mut(), saved.as_object())
    else {
        return;
    };
    for (key, default_value) in default_fields {
        let Some(saved_value) = saved_fields.get(key) else {
            continue;
        };
        if default_value.is_object() && saved_value.is_object() {
            merge_saved_encoding_options(default_value, saved_value);
        } else if json_value_kind(default_value) == json_value_kind(saved_value) {
            *default_value = saved_value.clone();
        }
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn parse_encoding_json_object(
    body: &[u8],
    type_name: &str,
) -> AppResult<serde_json::Map<String, Value>> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| encoding_type_error(type_name, body))?;
    match value {
        Value::Object(object) => Ok(object),
        other => {
            let serialized = other.to_string();
            Err(encoding_type_error(type_name, serialized.as_bytes()))
        }
    }
}

async fn save_encoding_options(
    state: &ApiState,
    auth: &AuthenticatedUser,
    setting_key: &str,
    defaults: &Value,
    type_name: &str,
    parameter_name: &str,
    body: &[u8],
) -> AppResult<()> {
    require_admin(auth)?;
    if body.is_empty() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: format!("SetOptions (Parameter '{parameter_name}')"),
        });
    }
    let object = parse_encoding_json_object(body, type_name)?;
    let allowed_keys = defaults
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys().map(String::as_str));
    let encoded = serde_json::to_string(&filtered_encoding_fields(allowed_keys, &object))
        .map_err(|error| AppError::InternalError(error.to_string()))?;
    emby_db::repo::settings::set(&state.db, setting_key, &encoded).await
}

fn encoding_type_error(type_name: &str, body: &[u8]) -> AppError {
    let body = String::from_utf8_lossy(body);
    let mut preview = body.chars().take(256).collect::<String>();
    if body.chars().count() > 256 {
        preview.push('…');
    }
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!(
            "Type definitions should start with a '{{', expecting serialized type '{type_name}', got string starting with: {preview}"
        ),
    }
}

async fn resolve_codec_parameter_definition(
    state: &ApiState,
    query: &CodecParametersQuery,
) -> AppResult<CodecParameterDefinition> {
    if let Some(context) = query.parameter_context.as_deref()
        && !matches!(context, "Playback" | "Conversion")
    {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: format!("Requested value '{context}' was not found."),
        });
    }
    let codec_id = query
        .codec_id
        .as_deref()
        .ok_or_else(|| AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'key')".into(),
        })?;
    let definition = codec_parameter_definition(codec_id).ok_or_else(codec_not_found_error)?;
    let available = video_codec_info(state).await;
    if !available
        .iter()
        .any(|codec| codec.get("Id").and_then(Value::as_str) == Some(codec_id))
    {
        return Err(codec_not_found_error());
    }
    Ok(definition)
}

fn codec_parameter_definition(codec_id: &str) -> Option<CodecParameterDefinition> {
    match codec_id {
        "V-E-libx264" => Some(CodecParameterDefinition {
            codec_id: "V-E-libx264",
            setting_key: "encoding_codec_parameters_libx264",
            type_name: "EncoderParametersH264LibX",
            display_name: "x264",
            defaults: SoftwareEncoderSettings {
                preset: "veryfast".into(),
                constant_rate_factor: 23,
                use_abr_mode: Some(false),
                x264_options: Some("subme=0:me_range=4:rc_lookahead=10:partitions=none".into()),
                profile_limit: None,
                thread_count: None,
            },
            supported_presets: &[
                "ultrafast",
                "superfast",
                "veryfast",
                "faster",
                "fast",
                "medium",
                "slow",
                "slower",
                "veryslow",
            ],
            supported_profiles: AVC_PROFILES,
        }),
        "V-E-libx265" => Some(CodecParameterDefinition {
            codec_id: "V-E-libx265",
            setting_key: "encoding_codec_parameters_libx265",
            type_name: "EncoderParametersH265LibX",
            display_name: "x265",
            defaults: SoftwareEncoderSettings {
                preset: "veryfast".into(),
                constant_rate_factor: 28,
                use_abr_mode: None,
                x264_options: None,
                profile_limit: None,
                thread_count: None,
            },
            supported_presets: X265_PRESETS,
            supported_profiles: &["HevcProfileMain", "HevcProfileMain10", "HevcProfileMainSP"],
        }),
        _ => None,
    }
}

fn codec_not_found_error() -> AppError {
    AppError::PlainText {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "Object reference not set to an instance of an object.".into(),
    }
}

async fn saved_codec_parameters(
    state: &ApiState,
    definition: &CodecParameterDefinition,
) -> AppResult<SoftwareEncoderSettings> {
    let Some(saved) = emby_db::repo::settings::get(&state.db, definition.setting_key).await? else {
        return Ok(definition.defaults.clone());
    };
    match serde_json::from_str(&saved) {
        Ok(fields) => definition.resolve(&fields, ParameterOrigin::Saved),
        Err(error) => {
            tracing::warn!(
                setting_key = definition.setting_key,
                %error,
                "Ignoring malformed saved codec parameters JSON; falling back to defaults"
            );
            Ok(definition.defaults.clone())
        }
    }
}

pub(super) async fn configured_software_encoder_settings(
    state: &ApiState,
    video_codec: &str,
) -> Option<SoftwareEncoderSettings> {
    let codec_id = match video_codec {
        "h264" => "V-E-libx264",
        "hevc" => "V-E-libx265",
        _ => return None,
    };
    let epoch = state.global_cache_epoch();
    if let Some(cached) = state.software_encoder_settings.get(codec_id)
        && cached.0 == epoch
    {
        return Some(cached.1.clone());
    }
    let definition = codec_parameter_definition(codec_id)?;
    match saved_codec_parameters(state, &definition).await {
        Ok(settings) => {
            if state.global_cache_epoch() == epoch {
                state
                    .software_encoder_settings
                    .insert(definition.codec_id, (epoch, settings.clone()));
            }
            Some(settings)
        }
        Err(error) => {
            tracing::warn!(codec_id, %error, "Failed to load encoder settings; using defaults");
            Some(definition.defaults)
        }
    }
}

async fn save_codec_parameters(
    state: &ApiState,
    auth: &AuthenticatedUser,
    definition: &CodecParameterDefinition,
    body: &[u8],
) -> AppResult<()> {
    require_admin(auth)?;
    if body.is_empty() {
        return Err(AppError::PlainText {
            status: StatusCode::BAD_REQUEST,
            message: "Value cannot be null. (Parameter 'encoderParameters')".into(),
        });
    }
    let object = parse_encoding_json_object(body, definition.type_name)?;
    let settings = definition.resolve(&object, ParameterOrigin::Update)?;
    let encoded = serde_json::to_string(&settings)
        .map_err(|error| AppError::InternalError(error.to_string()))?;
    emby_db::repo::settings::set(&state.db, definition.setting_key, &encoded).await?;
    state
        .software_encoder_settings
        .insert(definition.codec_id, (state.global_cache_epoch(), settings));
    Ok(())
}

fn filtered_encoding_fields<'a>(
    allowed_fields: impl IntoIterator<Item = &'a str>,
    supplied: &serde_json::Map<String, Value>,
) -> Value {
    let mut stored = serde_json::Map::new();
    for field in allowed_fields {
        if let Some(value) = supplied.get(field) {
            stored.insert(field.into(), value.clone());
        }
    }
    Value::Object(stored)
}

fn codec_parameter_editor_root(definition: &CodecParameterDefinition) -> Value {
    let preset = codec_preset_editor_item(definition);
    let crf = codec_crf_editor_item(definition);
    let thread_count = codec_thread_count_editor_item();
    let profile = codec_profile_editor_item(definition);
    let items = if definition.type_name == "EncoderParametersH264LibX" {
        vec![
            preset,
            crf,
            thread_count,
            json!({
                "AllowEmpty": false,
                "EditorType": "Boolean",
                "Name": "UseAbrMode",
                "Id": "UseAbrMode",
                "IsReadOnly": false,
                "IsAdvanced": true,
                "DisplayName": "以 ABR 模式编码",
                "Description": "这将以受限 ABR（平均比特率）模式进行编码。在这种情况下，CRF 参数将被忽略。",
                "FeatureRequiresPremiere": false
            }),
            json!({
                "MultiLine": false,
                "IsPassword": false,
                "EditorType": "Text",
                "Name": "X264Options",
                "Id": "X264Options",
                "AllowEmpty": true,
                "IsReadOnly": false,
                "IsAdvanced": true,
                "DisplayName": "LibX264 选项",
                "Description": "指定 libx264 内部选项列表",
                "FeatureRequiresPremiere": false
            }),
            profile,
        ]
    } else {
        vec![crf, preset, thread_count, profile]
    };
    json!({
        "PropertyConditions": [],
        "PostbackActions": [],
        "EditorItems": items,
        "EditorType": "Group",
        "Name": "ROOT",
        "Id": "ROOT",
        "AllowEmpty": false,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": definition.display_name,
        "FeatureRequiresPremiere": false
    })
}

fn codec_preset_editor_item(definition: &CodecParameterDefinition) -> Value {
    let description = if definition.type_name == "EncoderParametersH264LibX" {
        "选择较快的值以提高性能，或选择较慢的值以提高质量。"
    } else {
        "选择较快的值以提高性能，或选择较慢的值以提高质量"
    };
    json!({
        "EmptyItemTitle": "",
        "ShowAsRadio": false,
        "SelectOptions": preset_editor_options(definition),
        "StaticItemsSourceId": "SupportedPresets",
        "MultiLine": false,
        "EditorType": "SelectSingle",
        "Name": "Preset",
        "Id": "Preset",
        "AllowEmpty": false,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": "编码预设",
        "Description": description,
        "FeatureRequiresPremiere": false
    })
}

fn codec_crf_editor_item(definition: &CodecParameterDefinition) -> Value {
    let description = if definition.type_name == "EncoderParametersH264LibX" {
        "恒定码率因子 (CRF) 是 x264 编码器的默认质量设置。您可以将值设置在 1 到 51 之间，其中较低的值会带来更好的质量（但代价是文件尺寸更大）。合理值介于 18 和 28 之间。默认值为 23 。"
    } else {
        "恒定码率因子 (CRF) 是 x265 编码器的默认质量设置。您可以将值设置在 1 到 51 之间，其中较低的值会带来更好的质量（但代价是文件尺寸更大）。x265 的默认值是 28 ，您可以使用它作为调整起点。"
    };
    json!({
        "DecimalPlaces": 0,
        "MaxValue": MAX_CRF,
        "MinValue": MIN_CRF,
        "EditorType": "Numeric",
        "Name": "ConstantRateFactor",
        "Id": "ConstantRateFactor",
        "AllowEmpty": true,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": "恒定码率因子",
        "Description": description,
        "FeatureRequiresPremiere": false
    })
}

fn codec_thread_count_editor_item() -> Value {
    json!({
        "DecimalPlaces": 0,
        "MaxValue": MAX_ENCODER_THREADS,
        "MinValue": 0,
        "EditorType": "Numeric",
        "Name": "ThreadCount",
        "Id": "ThreadCount",
        "AllowEmpty": true,
        "IsReadOnly": false,
        "IsAdvanced": false,
        "DisplayName": "编码线程数",
        "Description": "指定用于编码的最大线程数（1 到 16）。0 或空表示“自动”。请注意，此设置是为了限制 CPU 资源。留空可获得最佳性能。",
        "FeatureRequiresPremiere": false
    })
}

fn codec_profile_editor_item(definition: &CodecParameterDefinition) -> Value {
    json!({
        "EmptyItemTitle": "",
        "ShowAsRadio": false,
        "SelectOptions": profile_editor_options(definition),
        "StaticItemsSourceId": "SupportedProfiles",
        "MultiLine": false,
        "EditorType": "SelectSingle",
        "Name": "ProfileLimit",
        "Id": "ProfileLimit",
        "AllowEmpty": true,
        "IsReadOnly": false,
        "IsAdvanced": true,
        "DisplayName": "编码配置限制",
        "Description": "设置允许的最高编码配置。",
        "FeatureRequiresPremiere": false
    })
}

fn preset_editor_options(definition: &CodecParameterDefinition) -> Vec<Value> {
    definition
        .supported_presets
        .iter()
        .map(|preset| {
            json!({
                "Value": preset,
                "Name": display_preset_name(preset),
                "IsEnabled": true
            })
        })
        .collect()
}

fn display_preset_name(preset: &str) -> String {
    let mut characters = preset.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    first.to_uppercase().collect::<String>() + characters.as_str()
}

fn profile_editor_options(definition: &CodecParameterDefinition) -> Vec<Value> {
    if definition.type_name == "EncoderParametersH264LibX" {
        return vec![
            json!({"Value": "", "Name": "", "IsEnabled": true}),
            json!({"Value": "AvcProfileBaseline", "Name": "Baseline Profile", "IsEnabled": true}),
            json!({"Value": "AvcProfileMain", "Name": "Main Profile", "IsEnabled": true}),
            json!({"Value": "AvcProfileHigh", "Name": "High Profile", "IsEnabled": true}),
            json!({"Value": "AvcProfileHigh10", "Name": "High 10 Profile", "IsEnabled": true}),
            json!({"Value": "AvcProfileHigh422", "Name": "High 4:2:2 Profile", "IsEnabled": true}),
            json!({"Value": "AvcProfileHigh444", "Name": "High 4:4:4 Predictive Profile", "IsEnabled": true}),
        ];
    }
    vec![
        json!({"Value": "", "Name": "", "IsEnabled": true}),
        json!({"Value": "HevcProfileMain", "Name": "Main Profile", "IsEnabled": true}),
        json!({"Value": "HevcProfileMain10", "Name": "Main 10 Profile", "IsEnabled": true}),
        json!({"Value": "HevcProfileMainSP", "Name": "Main Still Picture", "IsEnabled": true}),
    ]
}

async fn video_codec_info(state: &ApiState) -> Vec<Value> {
    // Use `get_or_try_init` so a transient FFmpeg probe failure logs a warning
    // without permanently poisoning the OnceCell cache with an empty list.
    match state
        .video_codec_info
        .get_or_try_init(|| async {
            let ffmpeg_path = &state.config.ffmpeg_path;
            let mut command = Command::new(ffmpeg_path);
            force_direct_media_network(
                command
                    .args(["-hide_banner", "-encoders"])
                    .kill_on_drop(true),
            );
            let output = command.output().await.map_err(|error| {
                format!(
                    "Cannot execute FFmpeg at '{}' to list encoders: {error}",
                    ffmpeg_path.display()
                )
            })?;
            if !output.status.success() {
                return Err(format!(
                    "FFmpeg encoder probe at '{}' exited with {}",
                    ffmpeg_path.display(),
                    output.status
                ));
            }
            Ok::<Vec<Value>, String>(video_codec_info_from_encoder_listing(
                &String::from_utf8_lossy(&output.stdout),
            ))
        })
        .await
    {
        Ok(codecs) => codecs.clone(),
        Err(error) => {
            tracing::warn!(%error, "FFmpeg video codec inventory probe failed");
            Vec::new()
        }
    }
}

fn video_codec_info_from_encoder_listing(available: &str) -> Vec<Value> {
    [
        ("libx264", x264_codec_info as fn() -> Value),
        ("libx265", x265_codec_info as fn() -> Value),
        ("mpeg4", mpeg4_codec_info as fn() -> Value),
        ("msmpeg4", msmpeg4_codec_info as fn() -> Value),
        ("libvpx", libvpx_codec_info as fn() -> Value),
    ]
    .into_iter()
    .filter_map(|(encoder, build)| encoder_is_available(available, encoder).then(build))
    .collect()
}

fn software_codec_info(
    framework_codec: &str,
    media_type_name: &str,
    video_media_type: &str,
    name: &str,
    supports_parameters: bool,
) -> Value {
    json!({
        "CodecDeviceInfo": software_codec_device(),
        "CodecKind": "Video",
        "CommandGenerator": {},
        "CompatibleDecoderFrameworks": [],
        "DefaultPriority": 0,
        "Direction": "Encoder",
        "FrameworkCodec": framework_codec,
        "Id": format!("V-E-{framework_codec}"),
        "IsEnabledByDefault": false,
        "IsHardwareCodec": false,
        "MediaTypeName": media_type_name,
        "Name": name,
        "ProfileAndLevelInformation": [],
        "ProfilesWithLevel": [],
        "SecondaryFramework": "None",
        "SupportedColorFormatStrings": [],
        "SupportedColorFormats": [],
        "SupportedLevels": [],
        "SupportedProfiles": [],
        "SupportsParameters": supports_parameters,
        "VideoMediaType": video_media_type,
    })
}

const X264_COLOR_FORMATS: &[&str] = &[
    "yuv420p",
    "yuvj420p",
    "yuv422p",
    "yuvj422p",
    "yuv444p",
    "yuvj444p",
    "nv12",
    "nv16",
    "nv21",
    "yuv420p10",
    "yuv422p10",
    "yuv444p10",
    "nv20",
    "gray",
    "gray10",
];
const X265_COLOR_FORMATS: &[&str] = &[
    "yuv420p",
    "yuvj420p",
    "yuv422p",
    "yuvj422p",
    "yuv444p",
    "yuvj444p",
    "gbrp",
    "yuv420p10",
    "yuv422p10",
    "yuv444p10",
    "gbrp10",
    "yuv420p12",
    "yuv422p12",
    "yuv444p12",
    "gbrp12",
    "gray",
    "gray10",
    "gray12",
];

fn set_color_formats(codec: &mut Value, formats: &[&str]) {
    codec["SupportedColorFormats"] = json!(formats);
    codec["SupportedColorFormatStrings"] = Value::Array(
        formats
            .iter()
            .map(|&format| match format {
                "gray" => Value::String("GRAY8".into()),
                _ => Value::String(format.to_ascii_uppercase()),
            })
            .collect(),
    );
}

fn x264_codec_info() -> Value {
    let mut codec = software_codec_info("libx264", "H.264 (AVC)", "h264", "x264", true);
    let level = avc_level();
    let profiles = AVC_PROFILES;
    codec["MaxBitRate"] = json!("781 Mbit/s");
    codec["MinConstantRateFactor"] = json!(MIN_CRF);
    codec["MaxConstantRateFactor"] = json!(MAX_CRF);
    set_color_formats(&mut codec, X264_COLOR_FORMATS);
    codec["SupportedPresets"] = json!([
        "superfast",
        "veryfast",
        "faster",
        "fast",
        "medium",
        "slow",
        "slower",
        "veryslow"
    ]);
    codec["SupportedProfiles"] = json!(profiles);
    codec["SupportedLevels"] = json!([
        "AvcLevel1b",
        "AvcLevel1",
        "AvcLevel11",
        "AvcLevel12",
        "AvcLevel13",
        "AvcLevel2",
        "AvcLevel21",
        "AvcLevel22",
        "AvcLevel3",
        "AvcLevel31",
        "AvcLevel32",
        "AvcLevel4",
        "AvcLevel41",
        "AvcLevel42",
        "AvcLevel5",
        "AvcLevel51",
        "AvcLevel52",
        "AvcLevel6",
        "AvcLevel61",
        "AvcLevel62"
    ]);
    codec["ProfileAndLevelInformation"] = Value::Array(
        profiles
            .iter()
            .map(|profile| json!({"Level": level.clone(), "Profile": avc_profile(profile)}))
            .collect(),
    );
    codec["ProfilesWithLevel"] = json!(
        profiles
            .iter()
            .map(|profile| json!({"Level": "AvcLevel62", "Profile": profile}))
            .collect::<Vec<_>>()
    );
    codec
}

fn x265_codec_info() -> Value {
    let mut codec = software_codec_info("libx265", "H.265 (HEVC)", "hevc", "x265", true);
    let level = hevc_level();
    let profiles = ["HevcProfileMain", "HevcProfileMain10"];
    codec["MaxBitRate"] = json!("234 Mbit/s");
    codec["MinConstantRateFactor"] = json!(MIN_CRF);
    codec["MaxConstantRateFactor"] = json!(MAX_CRF);
    set_color_formats(&mut codec, X265_COLOR_FORMATS);
    codec["SupportedPresets"] = json!(X265_PRESETS);
    codec["SupportedProfiles"] = json!(profiles);
    codec["SupportedLevels"] = json!([
        "HevcLevel1",
        "HevcLevel2",
        "HevcLevel21",
        "HevcLevel3",
        "HevcLevel31",
        "HevcLevel4",
        "HevcLevel41",
        "HevcLevel5",
        "HevcLevel51",
        "HevcLevel52",
        "HevcLevel6",
        "HevcLevel61",
        "HevcLevel62"
    ]);
    codec["ProfileAndLevelInformation"] = Value::Array(
        profiles
            .iter()
            .map(|profile| json!({"Level": level.clone(), "Profile": hevc_profile(profile)}))
            .collect(),
    );
    codec["ProfilesWithLevel"] = json!(
        profiles
            .iter()
            .map(|profile| json!({"Level": "HevcLevel62", "Profile": profile}))
            .collect::<Vec<_>>()
    );
    codec
}

fn mpeg4_codec_info() -> Value {
    software_codec_info("mpeg4", "MPEG-4", "mpeg4", "MPEG-4 part 2", false)
}

fn msmpeg4_codec_info() -> Value {
    software_codec_info(
        "msmpeg4",
        "MPEG-4 part 2 Microsoft variant version 3",
        "msmpeg4v3",
        "MPEG-4 part 2 (MS Variant 3)",
        false,
    )
}

fn libvpx_codec_info() -> Value {
    let mut codec = software_codec_info("libvpx", "VP8", "vp8", "libvpx VP8", false);
    let level = json!({
        "Description": "Default Level",
        "Id": "Vp8Levels.Vp8levelDefault",
        "Ordinal": 0,
        "ResolutionRateStrings": [],
        "ResolutionRates": [],
        "ResolutionRatesDisplay": "",
        "ShortName": "Vp8levelDefault"
    });
    let profile = json!({
        "BitDepths": [8],
        "Description": "Profile 0",
        "Details": "For non-zero values the encoder increasingly optimizes for reduced complexity playback on low powered devices at the expense of encode quality. For example using 1 tells the encoder only to use only bi-linear sub pixel filtering and a simplified loop filter. In general most users will want to set a value of 0 or ignore this parameter unless they are encoding high resolution content and require playback on very low power devices.",
        "Id": "Vp8Profiles.Vp8Profile0",
        "ShortName": "Vp8Profile0"
    });
    codec["MinConstantRateFactor"] = json!(4);
    codec["MaxConstantRateFactor"] = json!(63);
    codec["SupportedProfiles"] = json!(["Vp8Profile0"]);
    codec["SupportedLevels"] = json!(["Vp8levelDefault"]);
    codec["ProfileAndLevelInformation"] = json!([{"Level": level, "Profile": profile}]);
    codec["ProfilesWithLevel"] = json!([{"Level": "Vp8levelDefault", "Profile": "Vp8Profile0"}]);
    codec
}

fn avc_level() -> Value {
    json!({
        "Description": "Level 6.2",
        "Id": "AvcLevels.AvcLevel62",
        "MaxBitRate": "781 Mbit/s",
        "MaxBitRateDisplay": "781 Mbit/s",
        "Ordinal": 62,
        "ResolutionRateStrings": ["8192x4320@120", "7680x4320@129", "3840x2160@300"],
        "ResolutionRates": ["8192x4320@120", "7680x4320@129", "3840x2160@300"],
        "ResolutionRatesDisplay": "8192x4320@120, 7680x4320@129, 3840x2160@300",
        "ShortName": "AvcLevel62"
    })
}

fn avc_profile(profile: &str) -> Value {
    match profile {
        "AvcProfileBaseline" => json!({
            "BitDepths": [8],
            "Description": "Baseline Profile",
            "Details": "Primarily for low-cost applications that require additional data loss robustness, this profile is used in some videoconferencing and mobile applications. This profile includes all features that are supported in the Constrained Baseline Profile, plus three additional features that can be used for loss robustness (or for other purposes such as low-delay multi-point video stream compositing). The importance of this profile has faded somewhat since the definition of the Constrained Baseline Profile in 2009. All Constrained Baseline Profile bitstreams are also considered to be Baseline Profile bitstreams, as these two profiles share the same profile identifier code value.",
            "Id": "AvcProfiles.AvcProfileBaseline",
            "ShortName": "AvcProfileBaseline"
        }),
        "AvcProfileMain" => json!({
            "BitDepths": [8],
            "Description": "Main Profile",
            "Details": "This profile is used for standard-definition digital TV broadcasts that use the MPEG-4 format as defined in the DVB standard. It is not, however, used for high-definition television broadcasts, as the importance of this profile faded when the High Profile was developed in 2004 for that application.",
            "Id": "AvcProfiles.AvcProfileMain",
            "ShortName": "AvcProfileMain"
        }),
        "AvcProfileHigh" => json!({
            "BitDepths": [8],
            "Description": "High Profile",
            "Details": "The primary profile for broadcast and disc storage applications, particularly for high-definition television applications (for example, this is the profile adopted by the Blu-ray Disc storage format and the DVB HDTV broadcast service).",
            "Id": "AvcProfiles.AvcProfileHigh",
            "ShortName": "AvcProfileHigh"
        }),
        "AvcProfileHigh10" => json!({
            "BitDepths": [10],
            "Description": "High 10 Profile",
            "Details": "Going beyond typical mainstream consumer product capabilities, this profile builds on top of the High Profile, adding support for up to 10 bits per sample of decoded picture precision.",
            "Id": "AvcProfiles.AvcProfileHigh10",
            "ShortName": "AvcProfileHigh10"
        }),
        "AvcProfileHigh422" => json!({
            "BitDepths": [10],
            "Description": "High 4:2:2 Profile",
            "Details": "Primarily targeting professional applications that use interlaced video, this profile builds on top of the High 10 Profile, adding support for the 4:2:2 chroma subsampling format while using up to 10 bits per sample of decoded picture precision.",
            "Id": "AvcProfiles.AvcProfileHigh422",
            "ShortName": "AvcProfileHigh422"
        }),
        "AvcProfileHigh444" => json!({
            "BitDepths": [10, 12, 14],
            "Description": "High 4:4:4 Predictive Profile",
            "Details": "This profile builds on top of the High 4:2:2 Profile, supporting up to 4:4:4 chroma sampling, up to 14 bits per sample, and additionally supporting efficient lossless region coding and the coding of each picture as three separate color planes.",
            "Id": "AvcProfiles.AvcProfileHigh444",
            "ShortName": "AvcProfileHigh444"
        }),
        _ => unreachable!("unsupported AVC profile"),
    }
}

fn hevc_level() -> Value {
    json!({
        "Description": "Level 6.2",
        "Id": "HevcLevels.HevcLevel62",
        "MaxBitRate": "234 Mbit/s",
        "MaxBitRateDisplay": "234 Mbit/s",
        "Ordinal": 62,
        "ResolutionRateStrings": ["8192x8192@60", "8192x4320@120", "7680x4320@128", "3840x2160@300"],
        "ResolutionRates": ["8192x8192@60", "8192x4320@120", "7680x4320@128", "3840x2160@300"],
        "ResolutionRatesDisplay": "8192x8192@60, 8192x4320@120, 7680x4320@128, 3840x2160@300",
        "ShortName": "HevcLevel62"
    })
}

fn hevc_profile(profile: &str) -> Value {
    match profile {
        "HevcProfileMain" => json!({
            "BitDepths": [8],
            "Description": "Main Profile",
            "Details": "The Main profile allows for a bit depth of 8-bits per sample with 4:2:0 chroma sampling, which is the most common type of video used with consumer devices.",
            "Id": "HevcProfiles.HevcProfileMain",
            "ShortName": "HevcProfileMain"
        }),
        "HevcProfileMain10" => json!({
            "BitDepths": [8, 10],
            "Description": "Main 10 Profile",
            "Details": "The Main 10 profile allows for a bit depth of 8-bits to 10-bits per sample with 4:2:0 chroma sampling. allows for improved video quality since it can support video with a higher bit depth than what is supported by the Main profile.[140] Additionally, in the Main 10 profile 8-bit video can be coded with a higher bit depth of 10-bits, which allows improved coding efficiency compared to the Main profile.",
            "Id": "HevcProfiles.HevcProfileMain10",
            "ShortName": "HevcProfileMain10"
        }),
        _ => unreachable!("unsupported HEVC profile"),
    }
}

fn encoder_is_available(encoders: &str, name: &str) -> bool {
    encoders.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(parts.next(), Some(flags) if flags.starts_with('V')) && parts.next() == Some(name)
    })
}

fn software_codec_device() -> Value {
    json!({
        "Capabilities": {
            "SupportsHwUpload": false,
            "SupportsHwDownload": false,
            "SupportsStandaloneDeviceInit": false,
            "Supports10BitProcessing": false,
            "SupportsNativeToneMapping": false
        },
        "Adapter": 0,
        "Name": "Software Codec",
        "Desription": "Software Codec",
        "DeviceId": 0,
        "HardwareContextFramework": "None",
        "VendorId": 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_editor_and_command_use_the_same_effective_parameters() {
        use emby_media::command::{TranscodeParams, build_stream_args};

        let complete = json!({
            "Preset": "slow", "ConstantRateFactor": 20, "UseAbrMode": false,
            "ThreadCount": 4, "ProfileLimit": "AvcProfileHigh", "X264Options": "aq-mode=3"
        });
        for (id, codec, supplied, preset, crf) in [
            ("V-E-libx264", "h264", json!({}), "veryfast", 23),
            ("V-E-libx265", "hevc", json!({}), "veryfast", 28),
            ("V-E-libx264", "h264", json!({"Preset": "fast"}), "fast", 23),
            (
                "V-E-libx265",
                "hevc",
                json!({"ConstantRateFactor": 18}),
                "veryfast",
                18,
            ),
            ("V-E-libx264", "h264", complete.clone(), "slow", 20),
        ] {
            let definition = codec_parameter_definition(id).unwrap();
            let update = definition
                .resolve(supplied.as_object().unwrap(), ParameterOrigin::Update)
                .unwrap();
            let stored = serde_json::to_value(&update).unwrap();
            let settings = definition
                .resolve(stored.as_object().unwrap(), ParameterOrigin::Saved)
                .unwrap();
            let editor = settings.editor_object();
            assert_eq!(editor["Preset"], preset);
            assert_eq!(editor["ConstantRateFactor"], crf);
            let mut params = TranscodeParams {
                video_codec: Some(codec.into()),
                ..Default::default()
            };
            settings.apply_to(&mut params);
            let args = build_stream_args(&params);
            assert!(args.windows(2).any(|pair| pair == ["-preset", preset]));
            let crf = crf.to_string();
            assert!(args.windows(2).any(|pair| pair == ["-crf", crf.as_str()]));
            if codec == "h264" {
                let options = editor["X264Options"].as_str().unwrap();
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["-x264-params", options])
                );
            }
            if supplied == complete {
                assert_eq!(stored, complete);
                assert!(args.windows(2).any(|pair| pair == ["-threads", "4"]));
                assert!(args.windows(2).any(|pair| pair == ["-profile:v", "high"]));
            }
        }
    }

    #[test]
    fn invalid_codec_updates_are_rejected_and_legacy_damage_is_isolated() {
        let definition = codec_parameter_definition("V-E-libx264").unwrap();
        for invalid in [
            json!({"ConstantRateFactor": "23"}),
            json!({"ConstantRateFactor": 0}),
            json!({"ConstantRateFactor": 52}),
            json!({"ConstantRateFactor": 17.5}),
            json!({"ThreadCount": -1}),
            json!({"ThreadCount": 17}),
            json!({"Preset": true}),
            json!({"Preset": "unknown"}),
            json!({"UseAbrMode": "false"}),
            json!({"ProfileLimit": "HevcProfileMain"}),
            json!({"X264Options": []}),
        ] {
            assert!(matches!(
                definition.resolve(invalid.as_object().unwrap(), ParameterOrigin::Update),
                Err(AppError::ValidationError(_))
            ));
        }
        let legacy = json!({"Preset":"slow", "ConstantRateFactor":"bad", "ThreadCount":16});
        let settings = definition
            .resolve(legacy.as_object().unwrap(), ParameterOrigin::Saved)
            .unwrap();
        assert_eq!(settings.preset, "slow");
        assert_eq!(settings.constant_rate_factor, 23);
        assert_eq!(settings.thread_count, Some(16));
    }

    #[test]
    fn encoding_updates_only_keep_root_known_fields() {
        let defaults = tone_map_options_defaults();
        let allowed_keys: Vec<&str> = defaults
            .as_object()
            .expect("defaults object")
            .keys()
            .map(String::as_str)
            .collect();
        let partial = json!({"EnableSoftwareToneMapping": true});
        let partial_fields = partial.as_object().expect("partial object");
        assert_eq!(
            filtered_encoding_fields(allowed_keys.iter().copied(), partial_fields),
            json!({"EnableSoftwareToneMapping": true})
        );

        let editor_container = json!({
            "Object": {"EnableSoftwareToneMapping": true},
            "TypeName": "ToneMapOptions"
        });
        let editor_fields = editor_container.as_object().expect("editor container");
        assert_eq!(
            filtered_encoding_fields(allowed_keys.iter().copied(), editor_fields),
            json!({})
        );
    }

    #[test]
    fn saved_encoding_options_preserve_new_nested_defaults() {
        let mut effective = tone_map_options_defaults();
        let legacy_saved = json!({
            "EnableSoftwareToneMapping": true,
            "HardwareToneMapOptions": {},
            "SoftwareToneMapOptions": {"ToneMapSizeLimit": "720p"}
        });
        merge_saved_encoding_options(&mut effective, &legacy_saved);

        assert_eq!(effective["EnableSoftwareToneMapping"], true);
        assert_eq!(
            effective["HardwareToneMapOptions"]["NvidiaToneMapOptions"]["NvidiaToneMapAlgorithm"],
            "Hable"
        );
        assert_eq!(
            effective["SoftwareToneMapOptions"]["ToneMapSizeLimit"],
            "720p"
        );
        assert_eq!(
            effective["SoftwareToneMapOptions"]["SoftwareToneMapAlgorithm"],
            "Hable"
        );

        let mut subtitles = subtitle_options_defaults();
        merge_saved_encoding_options(
            &mut subtitles,
            &json!({"CensorCcWarning": false, "SubtitleOptionsAppearance": {}}),
        );
        assert!(subtitles["CensorCcWarning"]["CensorCcWarning"].is_object());
        assert!(subtitles["SubtitleOptionsAppearance"]["StyleOverrideOptions"].is_object());
    }

    #[test]
    fn tone_map_options_keep_embys_nested_configuration_shape() {
        let options =
            tone_map_options_with_visibility(tone_map_options_defaults(), &tone_map_visibility());
        assert!(options["OptionsVisibility"].is_object());
        assert!(options["HardwareToneMapOptions"]["OptionsVisibility"].is_object());
        assert!(
            options["HardwareToneMapOptions"]["NvidiaToneMapOptions"]["OptionsVisibility"]
                .is_object()
        );
        assert!(options["HardwareToneMapOptions"]["QuickSyncToneMapOptions"]
            ["QuickSyncOpenClToneMapOptions"]["OptionsVisibility"]
            .is_object());
        assert!(options["HardwareToneMapOptions"]["VaapiToneMapOptions"]
            ["VaapiOpenClToneMapOptions"]["OptionsVisibility"]
            .is_object());
        assert!(options["SoftwareToneMapOptions"]["OptionsVisibility"].is_object());
        assert_eq!(
            options["HardwareToneMapOptions"]["VaapiToneMapOptions"]["SupportedVariants"],
            json!(["None", "ExtraT", "Native"])
        );
    }

    #[test]
    fn subtitle_options_keep_embys_nested_configuration_shape() {
        let options = subtitle_options_with_capabilities(subtitle_options_defaults());
        assert!(options["CensorCcWarning"]["CensorCcWarning"].is_object());
        assert!(options["CensorOcrWarning"]["CensorOcrWarning"].is_object());
        assert_eq!(
            options["OptionsVisibility"]
                .as_object()
                .map(|fields| fields.len()),
            Some(5)
        );
        assert!(options["SubtitleOptionsAppearance"]["StyleOverrideOptions"].is_object());
        assert!(options["SubtitleOptionsClosedCaptions"].is_object());
        assert!(options["SubtitleOptionsContent"]["OptionsCensor"].is_object());
        assert_eq!(
            options["SubtitleOptionsOcr"]["OcrFeatures"]
                .as_array()
                .map(Vec::len),
            Some(9)
        );
        assert_eq!(options["SubtitleOptionsOcr"]["OcrModels"], json!([]));
    }

    #[test]
    fn video_codec_information_uses_embys_software_catalog() {
        let encoders = r#"
 V....D libx264              libx264 H.264
 V....D libx265              libx265 H.265
 V.S... mpeg4                MPEG-4 part 2
 V..... msmpeg4              MPEG-4 part 2 Microsoft variant version 3
 V....D libvpx               libvpx VP8
 V....D libvpx-vp9           libvpx VP9
 V....D libaom-av1           libaom AV1
"#;
        let codecs = video_codec_info_from_encoder_listing(encoders);
        assert_eq!(
            codecs
                .iter()
                .map(|codec| codec["Id"].as_str().expect("codec id"))
                .collect::<Vec<_>>(),
            vec![
                "V-E-libx264",
                "V-E-libx265",
                "V-E-mpeg4",
                "V-E-msmpeg4",
                "V-E-libvpx",
            ]
        );
        assert_eq!(codecs[0]["MaxBitRate"], "781 Mbit/s");
        assert_eq!(
            codecs[0]["ProfileAndLevelInformation"]
                .as_array()
                .map(Vec::len),
            Some(6)
        );
        assert_eq!(codecs[1]["MaxBitRate"], "234 Mbit/s");
        for (codec, count, gray_index) in [(&codecs[0], 15, 13usize), (&codecs[1], 18, 15)] {
            let formats = &codec["SupportedColorFormats"];
            let labels = &codec["SupportedColorFormatStrings"];
            assert_eq!(formats.as_array().map(Vec::len), Some(count));
            assert_eq!(labels.as_array().map(Vec::len), Some(count));
            assert_eq!(formats[gray_index], "gray");
            assert_eq!(labels[gray_index], "GRAY8");
            assert_eq!(labels[gray_index + 1], "GRAY10");
        }
        assert_eq!(codecs[0]["SupportedPresets"][0], "superfast");
        assert_eq!(codecs[1]["SupportedPresets"][0], "ultrafast");
        assert_eq!(
            codecs[1]["SupportedProfiles"],
            json!(["HevcProfileMain", "HevcProfileMain10"])
        );
        assert_eq!(codecs[2]["SupportsParameters"], false);
        assert_eq!(codecs[3]["VideoMediaType"], "msmpeg4v3");
        assert_eq!(codecs[4]["MinConstantRateFactor"], 4);
    }
}
