use super::*;

pub(super) async fn get_tone_map_options(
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

pub(super) async fn get_full_tone_map_options(
    State(state): State<ApiState>,
    Extension(auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    require_admin(&auth)?;
    tone_map_options_container(&state).await
}

pub(super) async fn get_public_tone_map_options(
    State(state): State<ApiState>,
    Extension(_auth): Extension<AuthenticatedUser>,
) -> AppResult<impl IntoResponse> {
    tone_map_options_container(&state).await
}

pub(super) async fn update_tone_map_options(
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

pub(super) fn tone_map_visibility() -> Value {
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

pub(super) fn tone_map_options_defaults() -> Value {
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

pub(super) fn tone_map_options_with_visibility(mut options: Value, visibility: &Value) -> Value {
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
