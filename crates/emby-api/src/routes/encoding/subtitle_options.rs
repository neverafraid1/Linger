use super::*;

pub(super) async fn get_subtitle_options(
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

pub(super) fn subtitle_options_defaults() -> Value {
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

pub(super) fn subtitle_options_with_capabilities(mut options: Value) -> Value {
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

pub(super) async fn update_subtitle_options(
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
