use super::*;
use crate::routes::range::OUT_OF_RANGE_MESSAGE;
use emby_media::command::ffmpeg_container_name;
use serde_json::json;

#[test]
fn clouddrive_excludes_remote_targets_and_preserves_local_paths() {
    for remote in [
        "ftp://example.com/a.mkv",
        "mms://example.com/a.mkv",
        "s3://bucket/a.mkv",
        "http://example.com/a.mkv",
        "https://example.com/a.mkv",
        "rtmp://example.com/a.mkv",
        "rtsp://example.com/a.mkv",
    ] {
        assert_eq!(local_clouddrive_target(remote), None, "{remote}");
    }
    for local in [
        "/CloudNAS/movie.mkv",
        r"C:\media\movie.mkv",
        r"\\nas\share\movie.mkv",
    ] {
        assert_eq!(local_clouddrive_target(local).as_deref(), Some(local));
    }
}

#[tokio::test]
async fn file_and_bif_byte_ranges_match() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("index.bif");
    let bytes = b"abcdef";
    tokio::fs::write(&path, bytes).await?;
    let mime = "application/octet-stream";
    for (range, status, content_range, expected) in [
        (None, 200, None, "abcdef"),
        (Some("bytes=3-1"), 200, None, "abcdef"),
        (Some("bytes=0-5"), 206, Some("bytes 0-5/6"), "abcdef"),
        (Some("bytes=2-3"), 206, Some("bytes 2-3/6"), "cd"),
        (Some("bytes=4-"), 206, Some("bytes 4-5/6"), "ef"),
        (Some("bytes=6-"), 416, None, OUT_OF_RANGE_MESSAGE),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(range) = range {
            headers.insert(header::RANGE, range.parse()?);
        }
        let file = serve_file_with_range(&path.to_string_lossy(), mime, headers.clone()).await;
        let bif = serve_bif_bytes(bytes.to_vec(), headers);
        assert_eq!(file.headers(), bif.headers());
        for response in [file, bif] {
            assert_eq!(response.status().as_u16(), status);
            let headers = response.headers();
            assert_eq!(
                headers
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok()),
                content_range
            );
            if status == 416 {
                assert_eq!(headers[header::CONTENT_TYPE], "text/plain");
            } else {
                assert_eq!(headers[header::CONTENT_TYPE], mime);
                assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
                assert_eq!(
                    headers[header::CONTENT_LENGTH].to_str()?.parse::<usize>()?,
                    expected.len()
                );
            }
            let body = axum::body::to_bytes(response.into_body(), 1024).await?;
            assert_eq!(&body[..], expected.as_bytes());
        }
    }
    Ok(())
}

fn hls_auth() -> AuthenticatedUser {
    AuthenticatedUser {
        user_id: uuid::Uuid::nil(),
        user_name: None,
        is_admin: false,
        is_api_key: false,
        device_id: "phone".into(),
        client_name: None,
        token: "token".into(),
        session_id: "client".into(),
    }
}

#[test]
fn master_refreshes_and_direct_media_requests_share_the_same_session() {
    let auth = hls_auth();
    let master: StreamQuery = serde_urlencoded::from_str(
        "VideoCodec=AVC&AudioCodec=opus&MediaSourceId=version%202&DeviceId=%20phone%20\
             &VideoBitRate=999999&StartTimeTicks=300000000&VttTimestampMap=112500",
    )
    .unwrap();
    let direct: StreamQuery = serde_urlencoded::from_str(
        "MediaSourceId=version%202&AudioCodec=libopus&VideoBitRate=1000000\
             &StartTimeTicks=300000000&VttTimestampMap=112500",
    )
    .unwrap();
    let expected = hls_playback(&direct, &auth, 42).session_id;
    assert!(expected.starts_with("implicit-"));
    for _ in 0..2 {
        let url = hls_media_playlist_url(&master, &auth, 42);
        let query = url.strip_prefix("main.m3u8?").unwrap();
        let mut media: StreamQuery = serde_urlencoded::from_str(query).unwrap();
        assert_eq!(media.play_session_id.take().unwrap(), expected);
        assert_eq!(
            media.timing.hls_clock(),
            HlsClock::new(Some(30.0), Some(112_500))
        );
        assert_eq!(hls_playback(&media, &auth, 42).session_id, expected);
        media.timing.vtt_timestamp_map = None;
        assert_ne!(hls_playback(&media, &auth, 42).session_id, expected);
    }
}

#[test]
fn direct_hls_refreshes_share_only_the_same_normalized_playback() {
    let auth = hls_auth();
    let key = |item, device, query: &str| {
        let q: StreamQuery = serde_urlencoded::from_str(query).unwrap();
        hls_session_id(
            &q,
            &auth,
            item,
            device,
            &normalize_requested_video_codec(q.video_codec.as_deref(), "h264"),
            &normalize_requested_audio_codec(q.audio_codec.as_deref(), "aac"),
        )
    };
    let first = key(1, "phone", "MediaSourceId=a&VideoCodec=AVC");
    assert!(first.starts_with("implicit-"));
    assert_eq!(first, key(1, "phone", "VideoCodec=h264&MediaSourceId=a"));
    assert_eq!(first, key(1, "phone", "MediaSourceId=a&PlaySessionId="));
    assert_ne!(first, key(2, "phone", "MediaSourceId=a"));
    assert_ne!(first, key(1, "tv", "MediaSourceId=a"));
    assert_ne!(first, key(1, "phone", "MediaSourceId=b"));
    assert_ne!(
        first,
        key(1, "phone", "MediaSourceId=a&VideoBitRate=900000")
    );
    assert_ne!(first, key(1, "phone", "MediaSourceId=a&AudioStreamIndex=2"));
    assert_eq!(key(1, "phone", "PlaySessionId=explicit"), "explicit");
}

#[test]
fn rewrite_hls_playlist_urls_prefixes_bare_segments() {
    let playlist = "#EXTM3U\n#EXTINF:3.0,\nabc_00000.ts\nnested/abc_00001.ts?x=1\n";
    let rewritten = rewrite_hls_playlist_urls(playlist, "tok", None);

    assert!(rewritten.contains("hls1/main/abc_00000.ts?api_key=tok"));
    assert!(rewritten.contains("nested/abc_00001.ts?x=1&api_key=tok"));
}

#[test]
fn segment_queries_preserve_the_selected_media_source() {
    for source in ["mediasource_42", "alternate + & version"] {
        let segment = rewrite_hls_playlist_urls("abc_00000.ts", "tok", Some(source));
        let (path, query) = segment.split_once('?').unwrap();
        assert_eq!(path, "hls1/main/abc_00000.ts");
        let parsed: StreamQuery = serde_urlencoded::from_str(query).unwrap();
        assert_eq!(parsed.media_source_id.as_deref(), Some(source));
    }
}

#[test]
fn rewrite_hls_playlist_urls_leaves_comments_and_existing_keys() {
    let playlist = "#EXTM3U\n#EXT-X-ENDLIST\nabc_00000.ts?api_key=old\n";
    let rewritten = rewrite_hls_playlist_urls(playlist, "tok", None);

    assert!(rewritten.contains("#EXT-X-ENDLIST"));
    assert!(rewritten.contains("abc_00000.ts?api_key=old"));
    assert!(!rewritten.contains("api_key=old&api_key=tok"));
}

#[test]
fn emby_bitrate_is_converted_from_bits_to_kilobits() {
    assert_eq!(bitrate_kbps(Some(500_000)), Some(500));
    assert_eq!(bitrate_kbps(Some(128_001)), Some(129));
    assert_eq!(bitrate_kbps(None), None);
}

#[test]
fn stream_extensions_select_http_mime_independently_of_muxer() {
    for (file, mime, muxer) in [
        ("stream.ts", "video/mp2t", "mpegts"),
        ("stream.mkv", "video/x-matroska", "matroska"),
        ("stream.AAC", "audio/aac", "adts"),
        ("stream.M4A", "audio/mp4", "mp4"),
    ] {
        let container = infer_stream_container(file, None);
        assert_eq!(container_to_mime(&container), mime);
        assert_eq!(ffmpeg_container_name(&container), muxer);
    }
    assert_eq!(infer_stream_container("stream.bin", Some("ts")), "ts");
}

#[test]
fn selected_hardware_backend_must_support_the_requested_video_codec() {
    use emby_media::hardware::HardwareAcceleration;

    assert_eq!(
        HardwareAcceleration::VideoToolbox.encoder_for("h264"),
        Some("h264_videotoolbox")
    );
    assert_eq!(HardwareAcceleration::VideoToolbox.encoder_for("av1"), None);
}

#[tokio::test]
async fn hls_subtitle_urls_serve_the_advertised_vtt_windows() {
    let runtime = Some(125_120_000);
    let manifest = hls_subtitle_playlist(SubtitlePlaylist {
        media_source_id: "source & 1",
        current_subtitle_stream_index: 3,
        subtitle_segment_length: 4,
        runtime_ticks: runtime,
        play_session_id: "session + 1",
        encoded_token: "token",
        ..Default::default()
    });
    let urls: Vec<_> = manifest
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    assert_eq!(urls.len(), 4);
    let file = std::env::temp_dir().join(format!("linlang-{}.srt", uuid::Uuid::new_v4()));
    tokio::fs::write(
        &file,
        "1\n00:00:01,000 --> 00:00:04,000\nFirst\n\n\
             2\n00:00:03,500 --> 00:00:05,000\nAcross\n\n\
             3\n00:00:04,000 --> 00:00:08,000\nSecond\n\n\
             4\n00:00:12,001 --> 00:00:12,512\nLast\n\n\
             5\n00:00:12,512 --> 00:00:13,000\nOutside\n",
    )
    .await
    .unwrap();
    let expected = [
        vec!["First", "Across"],
        vec!["Across", "Second"],
        vec![],
        vec!["Last"],
    ];
    for (url, cues) in urls.into_iter().zip(expected) {
        let (file_name, query) = url
            .strip_prefix("hls1/subs/")
            .unwrap()
            .split_once('?')
            .unwrap();
        let parsed: StreamQuery = serde_urlencoded::from_str(query).unwrap();
        assert_eq!(parsed.current_subtitle_stream_index, Some(3));
        assert_eq!(parsed.media_source_id.as_deref(), Some("source & 1"));
        assert_eq!(parsed.play_session_id.as_deref(), Some("session + 1"));
        assert!(query.contains("api_key=token"));
        let window = subtitle_segment_window(
            file_name,
            parsed.subtitle_segment_length.unwrap(),
            runtime,
            parsed.timing.hls_clock(),
        )
        .unwrap();
        let response = subtitles::serve_subtitle_file(
            file.to_str().unwrap(),
            SubtitleRequest::Hls(window),
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/vtt; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n"));
        let actual: Vec<_> = text
            .split("\n\n")
            .filter(|block| block.contains("-->"))
            .filter_map(|block| block.lines().last())
            .collect();
        assert_eq!(actual, cues);
        if cues.contains(&"Across") {
            assert!(text.contains("00:00:03.500 --> 00:00:05.000"));
        }
    }
    for missing in ["4.vtt", "18446744073709551615.vtt"] {
        assert!(subtitle_segment_window(missing, 4, runtime, HlsClock::default()).is_none());
    }
    tokio::fs::remove_file(file).await.unwrap();
}

#[test]
fn hls_subtitle_seek_advertises_the_remaining_windows_and_their_clock() {
    let timing: StreamTiming = serde_urlencoded::from_str("StartTimeTicks=300000000").unwrap();
    let manifest = hls_subtitle_playlist(SubtitlePlaylist {
        media_source_id: "source",
        subtitle_segment_length: 3,
        runtime_ticks: Some(345_000_000),
        clock: timing.hls_clock(),
        ..Default::default()
    });
    assert_eq!(manifest.matches("#EXTINF:").count(), 2);
    assert!(manifest.contains("#EXTINF:1.5,"));
    assert_eq!(
        manifest
            .matches("VttTimestampMap=2700000&StartTimeTicks=300000000")
            .count(),
        2
    );
}

#[test]
fn hls_subtitle_manifest_includes_source_and_positive_segment_lengths() {
    assert_eq!(
        hls_subtitle_playlist(SubtitlePlaylist {
            media_source_id: "mediasource_42",
            current_subtitle_stream_index: 3,
            subtitle_segment_length: 6,
            runtime_ticks: Some(125_120_000),
            manifest_subtitles: "vtt",
            play_session_id: "play-session",
            ..Default::default()
        }),
        "#EXTM3U\n\
             #EXT-X-TARGETDURATION:6\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:6,\n\
             hls1/subs/0.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXTINF:6,\n\
             hls1/subs/1.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXTINF:0.512,\n\
             hls1/subs/2.vtt?PlaySessionId=play-session&VttTimestampMap=0&CurrentSubtitleStreamIndex=3&SubtitleSegmentLength=6&MediaSourceId=mediasource_42\n\
             #EXT-X-ENDLIST\n"
    );
}

#[test]
fn hls_subtitle_manifest_uses_direct_relative_stream_for_non_positive_lengths() {
    assert_eq!(
        hls_subtitle_playlist(SubtitlePlaylist {
            media_source_id: "mediasource_42",
            current_subtitle_stream_index: 3,
            subtitle_segment_length: -1,
            runtime_ticks: Some(15_725_120_000),
            manifest_subtitles: "vtt",
            clock: HlsClock::new(None, Some(112_500)),
            ..Default::default()
        }),
        "#EXTM3U\n\
             #EXT-X-TARGETDURATION:1573\n\
             #EXT-X-VERSION:3\n\
             #EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXTINF:1573,\n\
             mediasource_42/Subtitles/3/Stream.vtt?AddVttTimeMap=true&VttTimestampMap=112500\n\
             #EXT-X-ENDLIST\n"
    );
    assert_eq!(hls_subtitle_duration_text(12_500_000), "1.25");

    let with_token = hls_subtitle_playlist(SubtitlePlaylist {
        media_source_id: "mediasource_42",
        current_subtitle_stream_index: 3,
        subtitle_segment_length: 0,
        runtime_ticks: Some(15_725_120_000),
        manifest_subtitles: "vtt",
        encoded_token: "tok123",
        clock: HlsClock::new(None, Some(112_500)),
        ..Default::default()
    });
    assert!(with_token.contains(
        "mediasource_42/Subtitles/3/Stream.vtt?AddVttTimeMap=true&VttTimestampMap=112500&api_key=tok123"
    ));

    let head_missing = missing_hls_subtitle_segment_response(false);
    assert_eq!(head_missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        head_missing.headers()[header::CONTENT_LENGTH],
        MISSING_HLS_SUBTITLE_SEGMENT_ERROR.len().to_string()
    );
}

#[test]
fn hls_subtitle_manifest_prefers_the_selected_media_source_duration() {
    let sources = json!([
        {"Id":"legacy-primary","RunTimeTicks":15_725_120_000i64},
        {"Id":"alternate-source","RunTimeTicks":42i64}
    ]);
    assert_eq!(
        selected_media_source_runtime_ticks(subtitles::selected_media_source(
            &sources,
            "mediasource_14",
            "mediasource_14",
        )),
        Some(15_725_120_000)
    );
    assert_eq!(
        selected_media_source_runtime_ticks(subtitles::selected_media_source(
            &sources,
            "mediasource_14",
            "alternate-source",
        )),
        Some(42)
    );
}

#[test]
fn hls_direct_stream_codecs_match_emby_h264_and_hevc_samples() {
    assert_eq!(
        hls_h264_codec("High", Some(51)).as_deref(),
        Some("avc1.640033")
    );
    assert_eq!(
        hls_h264_codec("Main", Some(30)).as_deref(),
        Some("avc1.4d001e")
    );
    assert_eq!(hls_stream_level(&json!({"Level": 41.0})), Some(41));
    assert_eq!(hls_hevc_codec("Main").as_deref(), Some("hvc1.1.4.L126.B0"));
    assert_eq!(
        hls_hevc_codec("Main 10").as_deref(),
        Some("hvc1.2.4.L150.B0")
    );
}

#[test]
fn hls_direct_stream_attributes_only_emit_complete_supported_codec_sets() {
    let hdr_aac = json!([
        {"Type":"Video","Codec":"hevc","Profile":"Main 10","ColorTransfer":"smpte2084"},
        {"Type":"Audio","Codec":"aac","Profile":"LC"}
    ]);
    assert_eq!(
        hls_direct_stream_attributes_for_streams(&hdr_aac),
        ",VIDEO-RANGE=PQ,CODECS=\"hvc1.2.4.L150.B0,mp4a.40.2\""
    );

    let unsupported_audio = json!([
        {"Type":"Video","Codec":"h264","Profile":"High","Level":41},
        {"Type":"aUdIo","Codec":"dts","Profile":"DTS-HD MA"},
        {"Type":"Audio","Codec":"aac","Profile":"LC"}
    ]);
    assert_eq!(
        hls_direct_stream_attributes_for_streams(&unsupported_audio),
        ""
    );
}

#[tokio::test]
async fn wait_for_playlist_fails_fast_when_ffmpeg_exits_early() {
    let missing = std::env::temp_dir().join(format!(
        "linlang-missing-playlist-{}.m3u8",
        uuid::Uuid::new_v4()
    ));
    let (exit_tx, exit_rx) = tokio::sync::watch::channel(false);
    let started = std::time::Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = exit_tx.send(true);
    });

    let result = wait_for_playlist(&missing, exit_rx, std::time::Duration::from_secs(12)).await;
    assert!(result.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[tokio::test]
async fn wait_for_playlist_serves_completed_playlist_after_fast_exit() {
    let playlist = std::env::temp_dir().join(format!(
        "linlang-ready-playlist-{}.m3u8",
        uuid::Uuid::new_v4()
    ));
    let (exit_tx, exit_rx) = tokio::sync::watch::channel(false);
    let playlist_writer = playlist.clone();
    tokio::spawn(async move {
        tokio::fs::write(&playlist_writer, "#EXTM3U\n#EXT-X-ENDLIST\n")
            .await
            .unwrap();
        let _ = exit_tx.send(true);
    });

    let content = wait_for_playlist(&playlist, exit_rx, std::time::Duration::from_secs(5))
        .await
        .unwrap();
    assert!(content.contains("#EXTM3U"));
    let _ = tokio::fs::remove_file(&playlist).await;
}

#[test]
fn ffmpeg_container_and_codec_normalization_handles_extensions_lists_and_casing() {
    assert_eq!(ffmpeg_container_name("mkv"), "matroska");
    assert_eq!(ffmpeg_container_name(".MKV"), "matroska");
    assert_eq!(ffmpeg_container_name("ts"), "mpegts");
    assert_eq!(ffmpeg_container_name("m2ts"), "mpegts");
    assert_eq!(ffmpeg_container_name("m4v"), "mp4");
    assert_eq!(
        normalize_requested_video_codec(Some("H264,HEVC"), "copy"),
        "h264"
    );
    assert_eq!(
        normalize_requested_video_codec(Some("avc,hevc"), "copy"),
        "h264"
    );
    assert_eq!(
        normalize_requested_audio_codec(Some("opus,aac"), "copy"),
        "libopus"
    );
    assert_eq!(
        normalize_requested_audio_codec(Some("Vorbis"), "copy"),
        "libvorbis"
    );
    assert_eq!(
        normalize_requested_audio_codec(Some("AAC,MP3"), "copy"),
        "aac"
    );
}

mod hls;
