use super::*;
use chrono::Utc;
use serde_json::json;

fn audio_stream(index: i32, lang: Option<&str>, title: Option<&str>, default: bool) -> MediaStream {
    MediaStream {
        index,
        stream_type: Some(MediaStreamType::Audio),
        language: lang.map(str::to_string),
        title: title.map(str::to_string),
        codec: Some("aac".to_string()),
        is_default: default,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn subtitle_stream(
    index: i32,
    lang: Option<&str>,
    title: Option<&str>,
    codec: &str,
    is_external: bool,
    path: Option<&str>,
    is_default: bool,
    is_forced: bool,
    is_hi: Option<bool>,
) -> MediaStream {
    MediaStream {
        index,
        stream_type: Some(MediaStreamType::Subtitle),
        language: lang.map(str::to_string),
        title: title.map(str::to_string),
        codec: Some(codec.to_string()),
        is_external,
        path: path.map(str::to_string),
        is_default,
        is_forced,
        is_hearing_impaired: is_hi,
        is_text_subtitle_stream: matches!(codec, "ass" | "ssa" | "subrip" | "srt" | "webvtt"),
        ..Default::default()
    }
}

fn default_effective_prefs() -> EffectiveTrackPreferences {
    EffectiveTrackPreferences::resolve(&PlaybackTrackPreferences::default(), &json!({}))
}

#[test]
fn subtitle_tie_breaking_strictly_respects_language_rank_then_external_text_ass() {
    let prefs = default_effective_prefs();
    let remembered = RememberedTracks::default();
    let media = Some("/media/Movie.mkv");

    // Language rank strictly beats external/ASS: zh-hans-bilingual PGS beats zh-hant external ASS
    let streams = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("繁体中文"),
            "ass",
            true,
            Some("/media/Movie.cht.ass"),
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简日双语"),
            "hdmv_pgs_subtitle",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    let selected = select_default_tracks(&streams, media, &prefs, &remembered, None, None);
    assert_eq!(selected.subtitle_index, Some(3));

    // Same language rank (zh-hans): external SRT beats embedded ASS
    let streams_ext = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简体"),
            "ass",
            false,
            None,
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chs"),
            None,
            "subrip",
            true,
            Some("/media/Movie.chs.srt"),
            false,
            false,
            None,
        ),
    ];
    let selected_ext = select_default_tracks(&streams_ext, media, &prefs, &remembered, None, None);
    assert_eq!(selected_ext.subtitle_index, Some(3));

    // Same language rank & embedded: ASS > SRT > PGS
    let streams_fmt = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简英双语"),
            "hdmv_pgs_subtitle",
            false,
            None,
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简英双语"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
        subtitle_stream(
            4,
            Some("chi"),
            Some("简英双语"),
            "ass",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    let selected_fmt = select_default_tracks(&streams_fmt, media, &prefs, &remembered, None, None);
    assert_eq!(selected_fmt.subtitle_index, Some(4));

    // When prefer_ass_subtitles = false, text (SRT) still beats PGS
    let mut prefs_no_ass = default_effective_prefs();
    prefs_no_ass.prefer_ass_subtitles = false;
    let streams_text_vs_pgs = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简体"),
            "PGSSUB",
            false,
            None,
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简体"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    let selected_text = select_default_tracks(
        &streams_text_vs_pgs,
        media,
        &prefs_no_ass,
        &remembered,
        None,
        None,
    );
    assert_eq!(selected_text.subtitle_index, Some(3));
}

#[test]
fn smart_mode_skips_regular_chinese_sub_for_mandarin_audio_and_picks_bilingual_for_japanese() {
    let prefs = default_effective_prefs();
    let remembered = RememberedTracks::default();

    // Mandarin audio + only regular Chinese sub -> Smart disables sub
    let mandarin_no_forced = vec![
        audio_stream(1, Some("chi"), Some("国语 5.1"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简中双语"),
            "ass",
            false,
            None,
            true,
            false,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&mandarin_no_forced, None, &prefs, &remembered, None, None),
        SelectedTracks {
            audio_index: Some(1),
            subtitle_index: None,
        }
    );

    // Mandarin audio + forced Chinese sub -> Smart picks forced sub
    let mandarin_with_forced = vec![
        audio_stream(1, Some("chi"), Some("国语 5.1"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简体中文"),
            "ass",
            false,
            None,
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简体强制"),
            "ass",
            false,
            None,
            false,
            true,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&mandarin_with_forced, None, &prefs, &remembered, None, None),
        SelectedTracks {
            audio_index: Some(1),
            subtitle_index: Some(3),
        }
    );

    // Cantonese audio counts as Chinese family -> Smart also skips regular Chinese sub
    let cantonese = vec![
        audio_stream(1, Some("yue"), Some("粤语"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简体中文"),
            "ass",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&cantonese, None, &prefs, &remembered, None, None).subtitle_index,
        None
    );

    // Japanese audio -> Smart picks 简中双语 ASS over 繁体 & SRT
    let japanese = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("繁体双语"),
            "ass",
            false,
            None,
            true,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简日双语"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
        subtitle_stream(
            4,
            Some("chi"),
            Some("简日双语"),
            "ass",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&japanese, None, &prefs, &remembered, None, None),
        SelectedTracks {
            audio_index: Some(1),
            subtitle_index: Some(4),
        }
    );
}

#[test]
fn subtitle_modes_always_default_only_forced_hearing_impaired_and_none() {
    let remembered = RememberedTracks::default();
    let streams = vec![
        audio_stream(1, Some("chi"), Some("国语"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简体中文"),
            "ass",
            false,
            None,
            false,
            false,
            Some(false),
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简体强制"),
            "subrip",
            false,
            None,
            false,
            true,
            Some(false),
        ),
        subtitle_stream(
            4,
            Some("chi"),
            Some("简体中文 (SDH)"),
            "subrip",
            false,
            None,
            false,
            false,
            Some(true),
        ),
        subtitle_stream(
            5,
            Some("eng"),
            Some("English"),
            "subrip",
            false,
            None,
            true,
            false,
            Some(false),
        ),
    ];

    // Always picks matching zh-hans even though audio is Mandarin
    let mut prefs = default_effective_prefs();
    prefs.subtitle_mode = "Always".into();
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
        Some(2)
    );

    // Always fallback when no language matches: picks is_default, else first subtitle
    let foreign_only = vec![
        audio_stream(1, Some("fra"), Some("French"), true),
        subtitle_stream(
            2,
            Some("fra"),
            Some("French"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("deu"),
            Some("German"),
            "subrip",
            false,
            None,
            true,
            false,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&foreign_only, None, &prefs, &remembered, None, None).subtitle_index,
        Some(3)
    );
    let foreign_no_default = vec![
        audio_stream(1, Some("fra"), Some("French"), true),
        subtitle_stream(
            2,
            Some("fra"),
            Some("French"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
        subtitle_stream(
            3,
            Some("deu"),
            Some("German"),
            "subrip",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(&foreign_no_default, None, &prefs, &remembered, None, None)
            .subtitle_index,
        Some(2)
    );

    // Default mode considers only is_default || is_forced, ranked by preference order
    prefs.subtitle_mode = "Default".into();
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
        Some(3)
    );

    // OnlyForced considers only is_forced
    prefs.subtitle_mode = "OnlyForced".into();
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
        Some(3)
    );

    // HearingImpaired prefers HI within language rank even when audio is Mandarin
    prefs.subtitle_mode = "HearingImpaired".into();
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
        Some(4)
    );

    // None always returns None
    prefs.subtitle_mode = "None".into();
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).subtitle_index,
        None
    );
}

#[test]
fn audio_avoids_commentary_and_distinguishes_mandarin_cantonese_and_original() {
    let remembered = RememberedTracks::default();
    let streams = vec![
        audio_stream(
            1,
            Some("chi"),
            Some("导演评论音轨 (Director's Commentary)"),
            true,
        ),
        audio_stream(2, Some("chi"), Some("粤语 5.1"), false),
        audio_stream(3, Some("chi"), Some("国语 5.1"), false),
        audio_stream(4, Some("eng"), Some("English 5.1"), false),
    ];

    // Original skips commentary even if commentary was marked default
    let mut prefs = default_effective_prefs();
    prefs.audio_language_order = vec!["original".into()];
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
        Some(2)
    );

    // Mandarin preference selects 国语
    prefs.audio_language_order = vec!["zh-mandarin".into(), "original".into()];
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
        Some(3)
    );

    // Cantonese preference selects 粤语
    prefs.audio_language_order = vec!["zh-cantonese".into(), "original".into()];
    assert_eq!(
        select_default_tracks(&streams, None, &prefs, &remembered, None, None).audio_index,
        Some(2)
    );

    // English commentary must not beat original Japanese audio when English is preferred
    let commentary_only_eng = vec![
        audio_stream(1, Some("jpn"), Some("Japanese 5.1"), true),
        audio_stream(2, Some("eng"), Some("Audio Description"), false),
    ];
    prefs.audio_language_order = vec!["eng".into(), "original".into()];
    assert_eq!(
        select_default_tracks(&commentary_only_eng, None, &prefs, &remembered, None, None)
            .audio_index,
        Some(1)
    );
}

#[test]
fn cross_episode_fingerprint_matches_across_index_shift_and_episode_rename() {
    let ep1_path = Some("/tv/Show/Season 1/Show.S01E01.1080p.mkv");
    let ep1_sub = subtitle_stream(
        5,
        Some("cht&jpn"),
        None,
        "ass",
        true,
        Some("/tv/Show/Season 1/Show.S01E01.1080p.cht&jpn.ass"),
        false,
        false,
        None,
    );
    let fp = TrackFingerprint::from_stream(&ep1_sub, ep1_path);
    assert_eq!(fp.language.as_deref(), Some("zho"));
    assert_eq!(fp.variant.as_deref(), Some("zh-hant-bilingual"));
    assert_eq!(fp.signature_label.as_deref(), Some("cht&jpn"));
    assert_eq!(fp.codec.as_deref(), Some("ass"));
    assert!(fp.is_external);

    // Episode 2 has different index (9 vs 5), different filename, and also a higher-priority chs&jpn sub
    let ep2_path = Some("/tv/Show/Season 1/Show.S01E02.1080p.mkv");
    let ep2_streams = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            7,
            Some("chs&jpn"),
            None,
            "ass",
            true,
            Some("/tv/Show/Season 1/Show.S01E02.1080p.chs&jpn.ass"),
            true,
            false,
            None,
        ),
        subtitle_stream(
            9,
            Some("cht&jpn"),
            None,
            "ass",
            true,
            Some("/tv/Show/Season 1/Show.S01E02.1080p.cht&jpn.ass"),
            false,
            false,
            None,
        ),
    ];

    let rows = vec![UserTrackSelectionRow {
        scope_type: "series".into(),
        scope_id: 100,
        track_type: "subtitle".into(),
        selection: serde_json::to_value(&fp).unwrap(),
        updated_at: Utc::now(),
    }];
    let remembered = RememberedTracks::from_rows(&rows);
    let prefs = default_effective_prefs();

    let selected = select_default_tracks(&ep2_streams, ep2_path, &prefs, &remembered, None, None);
    assert_eq!(selected.subtitle_index, Some(9));
}

#[test]
fn explicit_disabled_remembered_subtitle_keeps_next_episode_off() {
    let ep2_streams = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("简日双语"),
            "ass",
            false,
            None,
            true,
            false,
            None,
        ),
    ];
    let prefs = default_effective_prefs();

    // Explicit -1 request returns None directly
    assert_eq!(
        select_default_tracks(
            &ep2_streams,
            None,
            &prefs,
            &RememberedTracks::default(),
            None,
            Some(-1)
        )
        .subtitle_index,
        None
    );

    // Remembered disabled subtitle on series keeps next episode off
    let remembered = RememberedTracks {
        series_subtitle: Some(TrackFingerprint::disabled()),
        ..Default::default()
    };
    assert_eq!(
        select_default_tracks(&ep2_streams, None, &prefs, &remembered, None, None).subtitle_index,
        None
    );

    // Unless remember_subtitle_selections is disabled
    let mut prefs_no_mem = default_effective_prefs();
    prefs_no_mem.remember_subtitle_selections = false;
    assert_eq!(
        select_default_tracks(&ep2_streams, None, &prefs_no_mem, &remembered, None, None)
            .subtitle_index,
        Some(2)
    );
}

#[test]
fn missing_remembered_track_in_next_episode_falls_back_gracefully() {
    let ep1_path = Some("/tv/Show/Show.S01E01.mkv");
    let ep1_sub = subtitle_stream(
        3,
        Some("cht&jpn"),
        None,
        "ass",
        true,
        Some("/tv/Show/Show.S01E01.cht&jpn.ass"),
        false,
        false,
        None,
    );
    let remembered = RememberedTracks {
        series_subtitle: Some(TrackFingerprint::from_stream(&ep1_sub, ep1_path)),
        ..Default::default()
    };

    // Episode 2 lacks cht&jpn entirely, only has eng and chs&jpn
    let ep2_path = Some("/tv/Show/Show.S01E02.mkv");
    let ep2_streams = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("eng"),
            Some("English"),
            "subrip",
            true,
            Some("/tv/Show/Show.S01E02.eng.srt"),
            false,
            false,
            None,
        ),
        subtitle_stream(
            4,
            Some("chs&jpn"),
            None,
            "ass",
            true,
            Some("/tv/Show/Show.S01E02.chs&jpn.ass"),
            false,
            false,
            None,
        ),
    ];

    let prefs = default_effective_prefs();
    let selected = select_default_tracks(&ep2_streams, ep2_path, &prefs, &remembered, None, None);
    assert_eq!(selected.subtitle_index, Some(4));

    // Episode 2 lacks Chinese completely -> Smart falls back to None (does not pick English)
    let ep2_eng_only = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("eng"),
            Some("English"),
            "subrip",
            true,
            Some("/tv/Show/Show.S01E02.eng.srt"),
            false,
            false,
            None,
        ),
    ];
    let selected_none =
        select_default_tracks(&ep2_eng_only, ep2_path, &prefs, &remembered, None, None);
    assert_eq!(selected_none.subtitle_index, None);
}

#[test]
fn british_english_and_video_stem_do_not_trigger_chinese_variant_false_positives() {
    let ep_path = Some("/tv/Great.Britain.S01E01.mkv");
    let en_gb = subtitle_stream(
        2,
        Some("en-GB"),
        Some("English (GB)"),
        "subrip",
        true,
        Some("/tv/Great.Britain.S01E01.en-GB.srt"),
        false,
        false,
        None,
    );
    let fp = TrackFingerprint::from_stream(&en_gb, ep_path);
    assert_eq!(fp.language.as_deref(), Some("eng"));
    assert_eq!(fp.variant, None);
    assert_eq!(fp.signature_label.as_deref(), Some("en-gb"));
}

#[test]
fn effective_preferences_resolve_user_overrides_and_legacy_emby_fields() {
    let global = PlaybackTrackPreferences {
        audio_language_order: vec!["zh-mandarin".into(), "original".into()],
        subtitle_language_order: vec!["zh-hant-bilingual".into(), "zh-hant".into(), "zho".into()],
        subtitle_mode: "Always".into(),
        prefer_external_subtitles: true,
        prefer_ass_subtitles: true,
        prefer_text_subtitles: false,
    };

    // Empty user config inherits global defaults
    let inherited = EffectiveTrackPreferences::resolve(&global, &json!({}));
    assert_eq!(inherited.subtitle_mode, "Always");
    assert_eq!(
        inherited.audio_language_order,
        vec!["zh-mandarin", "original"]
    );
    assert_eq!(
        inherited.subtitle_language_order,
        vec!["zh-hant-bilingual", "zh-hant", "zho"]
    );
    assert!(!inherited.prefer_text_subtitles);

    // Legacy Emby client fields expand Chinese subtitle pref using global Chinese order
    let legacy = EffectiveTrackPreferences::resolve(
        &global,
        &json!({
            "PlayDefaultAudioTrack": false,
            "AudioLanguagePreference": "ja",
            "SubtitleLanguagePreference": "chi",
            "SubtitleMode": "Smart"
        }),
    );
    assert_eq!(legacy.audio_language_order, vec!["jpn", "original"]);
    assert_eq!(
        legacy.subtitle_language_order,
        vec!["zh-hant-bilingual", "zh-hant", "zho"]
    );
    // Default "Smart" without LinlangCustomSubtitleMode still inherits global "Always"
    assert_eq!(legacy.subtitle_mode, "Always");

    // Explicit LinlangCustomSubtitleMode = true lets user force "Smart" over global "Always"
    let custom_smart = EffectiveTrackPreferences::resolve(
        &global,
        &json!({
            "LinlangCustomSubtitleMode": true,
            "SubtitleMode": "Smart",
            "LinlangAudioLanguageOrder": ["zh-cantonese", "original"],
            "LinlangSubtitleLanguageOrder": ["eng"],
            "LinlangPreferExternalSubtitles": false,
            "LinlangPreferTextSubtitles": true
        }),
    );
    assert_eq!(custom_smart.subtitle_mode, "Smart");
    assert_eq!(
        custom_smart.audio_language_order,
        vec!["zh-cantonese", "original"]
    );
    assert_eq!(custom_smart.subtitle_language_order, vec!["eng"]);
    assert!(!custom_smart.prefer_external_subtitles);
    assert!(custom_smart.prefer_text_subtitles);
}

#[test]
fn remembered_track_rejects_language_and_variant_conflicts_with_generic_titles() {
    // Episode 1 remembered English audio titled "5.1" must NOT match Episode 2 Japanese audio titled "5.1".
    let ep1_eng_audio = audio_stream(1, Some("eng"), Some("5.1"), false);
    let remembered_audio = RememberedTracks {
        series_audio: Some(TrackFingerprint::from_stream(&ep1_eng_audio, None)),
        ..Default::default()
    };
    let ep2_audio_streams = vec![
        audio_stream(1, Some("jpn"), Some("5.1"), false),
        audio_stream(2, Some("chi"), Some("国语"), true),
    ];
    let mut prefs = default_effective_prefs();
    prefs.audio_language_order = vec!["zh-mandarin".into(), "original".into()];
    let selected_audio = select_default_tracks(
        &ep2_audio_streams,
        None,
        &prefs,
        &remembered_audio,
        None,
        None,
    );
    assert_eq!(selected_audio.audio_index, Some(2));

    // Episode 1 remembered English subtitle titled "Forced" must NOT match Episode 2 Chinese subtitle titled "Forced".
    let ep1_eng_forced = subtitle_stream(
        2,
        Some("eng"),
        Some("Forced"),
        "subrip",
        false,
        None,
        false,
        true,
        None,
    );
    let remembered_sub = RememberedTracks {
        series_subtitle: Some(TrackFingerprint::from_stream(&ep1_eng_forced, None)),
        ..Default::default()
    };
    let ep2_sub_streams = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("chi"),
            Some("Forced"),
            "subrip",
            false,
            None,
            false,
            true,
            None,
        ),
        subtitle_stream(
            3,
            Some("chi"),
            Some("简日双语"),
            "ass",
            false,
            None,
            false,
            false,
            None,
        ),
    ];
    let selected_sub = select_default_tracks(
        &ep2_sub_streams,
        None,
        &default_effective_prefs(),
        &remembered_sub,
        None,
        None,
    );
    assert_eq!(selected_sub.subtitle_index, Some(3));

    // Even with SubtitleMode=None, English "Forced" must not cross-match Chinese "Forced".
    let mut prefs_none = default_effective_prefs();
    prefs_none.subtitle_mode = "None".into();
    assert_eq!(
        select_default_tracks(
            &ep2_sub_streams,
            None,
            &prefs_none,
            &remembered_sub,
            None,
            None
        )
        .subtitle_index,
        None
    );

    // Explicit script variant conflict with identical generic title ("Forced") must also be rejected.
    let ep1_hans_forced = subtitle_stream(
        2,
        Some("zh-hans"),
        Some("Forced"),
        "subrip",
        false,
        None,
        false,
        true,
        None,
    );
    let remembered_hans = RememberedTracks {
        series_subtitle: Some(TrackFingerprint::from_stream(&ep1_hans_forced, None)),
        ..Default::default()
    };
    let ep2_hant_forced = vec![
        audio_stream(1, Some("jpn"), Some("Japanese"), true),
        subtitle_stream(
            2,
            Some("zh-hant"),
            Some("Forced"),
            "subrip",
            false,
            None,
            false,
            true,
            None,
        ),
    ];
    assert_eq!(
        select_default_tracks(
            &ep2_hant_forced,
            None,
            &prefs_none,
            &remembered_hans,
            None,
            None,
        )
        .subtitle_index,
        None
    );
}
