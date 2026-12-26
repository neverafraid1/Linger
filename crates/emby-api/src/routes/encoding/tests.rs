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
        options["HardwareToneMapOptions"]["NvidiaToneMapOptions"]["OptionsVisibility"].is_object()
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
