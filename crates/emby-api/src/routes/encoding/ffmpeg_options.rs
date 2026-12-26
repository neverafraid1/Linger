use super::*;

pub(super) async fn get_ffmpeg_options(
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

pub(super) async fn update_ffmpeg_options(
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

pub(super) fn encoding_caption(caption: &str) -> Value {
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
