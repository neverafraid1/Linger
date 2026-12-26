use super::*;

pub(super) async fn get_codec_parameters(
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

pub(super) async fn update_codec_parameters(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
    Query(query): Query<CodecParametersQuery>,
    body: Bytes,
) -> AppResult<impl IntoResponse> {
    let definition = resolve_codec_parameter_definition(&state, &query).await?;
    save_codec_parameters(&state, &auth, &definition, &body).await?;
    Ok(StatusCode::NO_CONTENT)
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

pub(super) fn codec_parameter_definition(codec_id: &str) -> Option<CodecParameterDefinition> {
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

pub(super) fn codec_not_found_error() -> AppError {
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

pub(in crate::routes) async fn configured_software_encoder_settings(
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

pub(super) fn filtered_encoding_fields<'a>(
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
