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
}

#[test]
fn only_embedded_subtitles_need_the_mount_guard() {
    let mut source = MediaSourceInfo::default();
    assert!(!needs_embedded_subtitle_check(&source));
    source.media_streams.push(MediaStream {
        stream_type: Some(MediaStreamType::Audio),
        ..Default::default()
    });
    assert!(!needs_embedded_subtitle_check(&source));
    source.media_streams.push(MediaStream {
        stream_type: Some(MediaStreamType::Subtitle),
        codec: Some("srt".into()),
        is_external: true,
        ..Default::default()
    });
    assert!(!needs_embedded_subtitle_check(&source));
    source.media_streams[1].is_external = false;
    source.media_streams[1].path = Some("movie.srt".into());
    assert!(!needs_embedded_subtitle_check(&source));
    source.media_streams[1].path = None;
    source.media_streams[1].is_external_url = Some(true);
    source.media_streams[1].delivery_url = Some("https://example.invalid/movie.srt".into());
    assert!(!needs_embedded_subtitle_check(&source));
    source.media_streams[1].delivery_url = None;
    assert!(needs_embedded_subtitle_check(&source));
    source.media_streams[1].codec = Some("hdmv_pgs_subtitle".into());
    assert!(!needs_embedded_subtitle_check(&source));
}

#[tokio::test]
async fn clouddrive_subtitle_guard_fails_closed_on_cold_error() {
    let cd = emby_clouddrive::CloudDriveService::new(Default::default());
    // 1. Unconfigured CloudDrive2 -> allows local embedded subtitle extraction.
    assert!(!cd.is_managed_media_path("/srv/local/Movie.mkv").await);

    // 2. Configured CloudDrive2 with unreachable gRPC on cold start (no prior mounts):
    //    must fail closed (`true`) rather than pulling multi-GB files over FUSE.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);
    let cd_cfg = emby_clouddrive::CloudDriveConfig {
        cloud_drive_url: format!("http://127.0.0.1:{closed_port}"),
        api_token: "tok".into(),
        ..Default::default()
    };
    cd.reconfigure(cd_cfg);
    let (c1, c2) = tokio::join!(
        cd.is_managed_media_path("/CloudNAS/115/Movie.mkv"),
        cd.is_managed_media_path("/CloudNAS/115/Other.mkv"),
    );
    assert!(c1 && c2, "cold-boot CD2 error must fail closed");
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
                is_default: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let audio_index = |source: &MediaSourceInfo, requested| {
        use emby_app::track_selection::{EffectiveTrackPreferences, select_default_tracks};
        select_default_tracks(
            &source.media_streams,
            source.path.as_deref(),
            &EffectiveTrackPreferences::resolve(&Default::default(), &json!({})),
            &Default::default(),
            requested,
            None,
        )
        .audio_index
    };
    let url_for = |source: &MediaSourceInfo| {
        build_transcoding_url(
            "1",
            "device",
            "source",
            "session",
            "",
            &query,
            audio_index(source, query.audio_stream_index),
            None,
            true,
            true,
        )
    };
    let url = url_for(&source);
    assert!(url.contains("AudioStreamIndex=4"));
    assert!(!url.contains("AudioStreamIndex=0"));
    assert_eq!(audio_index(&source, Some(2)), Some(2));
    source.media_streams[2].is_default = false;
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
    let (request, body) = parse_playback_info_request(&headers, br#"{"MediaSourceId":"source"}"#);
    assert_eq!(request.media_source_id, None);
    assert_eq!(body, Value::Null);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let (request, body) = parse_playback_info_request(&headers, br#"{"MediaSourceId":"source"}"#);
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

#[test]
fn playback_urls_are_derived_from_this_request() {
    let query = PlaybackInfoQuery::default();
    let ctx = PlaybackSourceConfigContext {
        fallback_item_id: "1",
        device_id: "device",
        play_session_id: "current",
        token: "new",
        query: &query,
        enable_subtitle_extraction: false,
        allow_direct_play: true,
        allow_direct_stream: true,
        allow_transcoding: true,
        video_transcoding_allowed: true,
        audio_transcoding_allowed: true,
    };
    let mut source = MediaSourceInfo {
        direct_stream_url: Some("/obsolete".into()),
        transcoding_url: Some("/obsolete".into()),
        video_type: Some("VideoFile".into()),
        read_at_native_framerate: true,
        supports_direct_stream: true,
        supports_transcoding: true,
        ..Default::default()
    };
    configure_media_source_for_playback(
        &mut source,
        &ctx,
        false,
        emby_app::track_selection::SelectedTracks {
            audio_index: Some(2),
            subtitle_index: None,
        },
    );
    let value = json!(source);
    for key in ["DirectStreamUrl", "TranscodingUrl"] {
        let url = value[key].as_str().unwrap();
        assert!(url.contains("PlaySessionId=current") && url.contains("api_key=new"));
    }
    assert_eq!(value["ItemId"], "1");
    assert_eq!(value["ReadAtNativeFramerate"], false);
    assert!(value.get("VideoType").is_none());
}
