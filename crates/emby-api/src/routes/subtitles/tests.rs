use super::*;
use std::time::Duration;

#[test]
fn subtitle_aliases_are_visible_to_the_path_normalizer() {
    use crate::middleware::path_normalizer::canonicalize_emby_path;

    for prefix in ["/Videos", "/Items"] {
        for suffix in [
            "/42/src/Subtitles/1/Stream.vtt",
            "/42/src/Subtitles/1/100/Stream.vtt",
            "/42/Subtitles",
            "/42/MediaSources/src/Subtitles/1",
            "/42/Subtitles/1",
            "/42/Subtitles/1/Delete",
        ] {
            let path = format!("{prefix}{suffix}");
            assert_eq!(canonicalize_emby_path(&path.to_ascii_lowercase()), path);
        }
    }
}

#[tokio::test]
async fn concurrent_subtitle_saves_isolate_same_title_and_failed_save_cleanup() {
    let dir = std::env::temp_dir().join(format!("linlang-subtitles-{}", Uuid::new_v4()));
    let first = ManagedSubtitle {
        data: b"first",
        display_title: "download.srt",
        format: "srt",
        language: "und",
        is_forced: false,
        is_hearing_impaired: false,
    };
    let second = ManagedSubtitle {
        data: b"second",
        ..first
    };
    let (one, two) = tokio::try_join!(
        write_managed_subtitle(&dir, &first),
        write_managed_subtitle(&dir, &second),
    )
    .unwrap();
    let (first_path, cleanup) = one;
    let (second_path, mut published) = two;
    published.disarm();
    assert_ne!(first_path, second_path);
    assert_eq!(tokio::fs::read(&first_path).await.unwrap(), b"first");
    cleanup.remove_now().await;
    assert!(!tokio::fs::try_exists(first_path).await.unwrap());
    assert_eq!(tokio::fs::read(second_path).await.unwrap(), b"second");
    tokio::fs::remove_dir_all(dir).await.unwrap();
}

#[test]
fn opensubtitles_errors_map_to_local_http_statuses() {
    use crate::opensubtitles::classify_opensubtitles_http_status;

    let bad_proxy = OpenSubtitlesClient::new(OpenSubtitlesConfig {
        api_key: String::new(),
        username: None,
        password: None,
        http_proxy: Some("://not-a-valid-proxy".into()),
    })
    .err()
    .expect("invalid proxy must fail");
    assert_eq!(bad_proxy.into_response().status(), StatusCode::BAD_REQUEST);

    for (upstream, expected) in [
        (StatusCode::UNAUTHORIZED, StatusCode::BAD_REQUEST),
        (StatusCode::FORBIDDEN, StatusCode::BAD_REQUEST),
        (
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (StatusCode::INTERNAL_SERVER_ERROR, StatusCode::BAD_GATEWAY),
    ] {
        let error = classify_opensubtitles_http_status("search", upstream);
        assert_eq!(error.into_response().status(), expected);
    }
}

#[test]
fn srt_to_webvtt_rewrites_timestamp_separator() {
    let vtt = emby_media::subtitle::convert(
        "1\r\n00:00:01,250 --> 00:00:02,500\r\nhello\r\n",
        emby_media::subtitle::SubtitleFormat::Srt,
        emby_media::subtitle::SubtitleFormat::Vtt,
    )
    .unwrap();
    assert!(vtt.starts_with("WEBVTT\n\n"));
    assert!(vtt.contains("00:00:01.250 --> 00:00:02.500"));
    assert!(vtt.contains("hello"));
}

#[tokio::test]
async fn attachment_cache_separates_indices_without_changing_download_names() {
    let root = std::env::temp_dir().join(format!("linlang-attachment-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    for name in ["font.ttf", "attachment.bin"] {
        for index in [2, 3] {
            let path = root.join(attachment_cache_name(index, name));
            tokio::fs::write(&path, [index as u8]).await.unwrap();
        }
        for index in [2, 3] {
            let path = root.join(attachment_cache_name(index, name));
            let response = serve_attachment_file(path.to_str().unwrap(), name).await;
            assert_eq!(
                response.headers()[header::CONTENT_DISPOSITION]
                    .to_str()
                    .unwrap(),
                format!("attachment; filename=\"{name}\"")
            );
            let data = axum::body::to_bytes(response.into_body(), 16)
                .await
                .unwrap();
            assert_eq!(data.as_ref(), &[index as u8]);
        }
    }
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn attachment_dump_requires_nonempty_data_and_cleans_up_on_early_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("font.ttf");
    assert!(!has_attachment_data(&path).await.unwrap());
    {
        let _guard = TempFileGuard::new(path.clone());
        tokio::fs::write(&path, []).await.unwrap();
        assert!(!has_attachment_data(&path).await.unwrap());
        tokio::fs::write(&path, b"font").await.unwrap();
        assert!(has_attachment_data(&path).await.unwrap());
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while tokio::fs::try_exists(&path).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("temporary attachment still exists two seconds after dropping the guard");
}

#[test]
fn sanitize_attachment_filename_removes_path_characters() {
    assert_eq!(
        sanitize_attachment_filename("../Fonts:Main.ttf"),
        "_Fonts_Main.ttf"
    );
    assert_eq!(sanitize_attachment_filename("..."), "attachment.bin");
}

#[test]
fn embedded_subtitle_extraction_only_accepts_text_streams() {
    assert!(is_text_subtitle_stream(&json!({
        "Codec": "subrip",
        "IsTextSubtitleStream": true
    })));
    assert!(!is_text_subtitle_stream(&json!({
        "Codec": "hdmv_pgs_subtitle",
        "IsTextSubtitleStream": false
    })));
    assert!(subtitle_output_format("vtt").is_ok());
    assert!(subtitle_output_format("pgs").is_err());
}

#[test]
fn subtitle_window_filters_by_cue_start_and_rebases_timestamps() {
    let input = b"WEBVTT\n\n00:59.000 --> 01:00.000\nbefore\n\n01:20.410 --> 01:21.620\nfirst\n\n01:29.630 --> 01:33.140\nlast\n";
    let output = apply_subtitle_window(
        input.to_vec(),
        "vtt",
        SubtitleWindow {
            start_ticks: Some(800_000_000),
            end_ticks: Some(100_000_000),
            copy_timestamps: false,
            ..Default::default()
        },
    );
    let output = String::from_utf8(output).unwrap();

    assert!(!output.contains("before"));
    assert!(output.contains("00:00.410 --> 00:01.620"));
    // Emby retains a cue that starts inside the end window, even if it
    // finishes after the window boundary.
    assert!(output.contains("00:09.630 --> 00:13.140"));
}

#[tokio::test]
async fn subtitle_query_emits_vtt_time_map_and_parsed_cue_lru_cache_slices_in_memory() {
    let q: SubtitleStreamQuery = serde_urlencoded::from_str(
        "AddVttTimeMap=true&VttTimestampMap=2700000&StartTimeTicks=300000000",
    )
    .unwrap();
    let win = q.window(None);
    assert_eq!(win.start_ticks, Some(300_000_000));
    assert_eq!(win.vtt_time_map_mpegts, Some(2_700_000));

    let dir = tempfile::tempdir().unwrap();
    let srt_path = dir.path().join("episode.srt");
    tokio::fs::write(
        &srt_path,
        "1\n00:00:05,000 --> 00:00:08,000\nEarly\n\n\
             2\n00:00:29,500 --> 00:00:32,000\nSpanning\n\n\
             3\n00:00:31,000 --> 00:00:34,000\nSeeked\n",
    )
    .await
    .unwrap();

    // 1. Direct stream with AddVttTimeMap=true emits X-TIMESTAMP-MAP header and rebases to StartTimeTicks.
    let (direct_bytes, direct_mime) = read_subtitle_payload(
        srt_path.to_str().unwrap(),
        SubtitleRequest::Direct {
            format: "vtt".into(),
            window: win,
        },
    )
    .await
    .unwrap();
    assert_eq!(direct_mime, "text/vtt");
    let direct_vtt = String::from_utf8(direct_bytes).unwrap();
    assert!(
        direct_vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2700000,LOCAL:00:00:00.000\n\n")
    );
    assert!(!direct_vtt.contains("Early"));
    assert!(direct_vtt.contains("00:00:01.000 --> 00:00:04.000\nSeeked"));

    // 2. HLS segment request populates PARSED_SUBTITLE_CACHE and slices cues via binary search.
    let clock = HlsClock::new(Some(30.0), Some(2_700_000));
    let hls_win = HlsSubtitleWindow::at_clock(0, 3, 600_000_000, clock).unwrap();
    let (hls_bytes_1, _) =
        read_subtitle_payload(srt_path.to_str().unwrap(), SubtitleRequest::Hls(hls_win))
            .await
            .unwrap();
    let (hls_bytes_2, _) =
        read_subtitle_payload(srt_path.to_str().unwrap(), SubtitleRequest::Hls(hls_win))
            .await
            .unwrap();
    assert_eq!(hls_bytes_1, hls_bytes_2);
    let hls_vtt = String::from_utf8(hls_bytes_1).unwrap();
    assert!(hls_vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:2700000,LOCAL:00:00:30.000\n\n"));
    assert!(!hls_vtt.contains("Early"));
    assert!(hls_vtt.contains("Spanning"));
    assert!(hls_vtt.contains("Seeked"));

    // 3. CopyTimestamps=true with StartTimeTicks > 0 anchors LOCAL: to the window start.
    let copy_q: SubtitleStreamQuery = serde_urlencoded::from_str(
        "AddVttTimeMap=true&VttTimestampMap=0&StartTimeTicks=300000000&CopyTimestamps=true",
    )
    .unwrap();
    let (copy_bytes, _) = read_subtitle_payload(
        srt_path.to_str().unwrap(),
        SubtitleRequest::Direct {
            format: "vtt".into(),
            window: copy_q.window(None),
        },
    )
    .await
    .unwrap();
    let copy_vtt = String::from_utf8(copy_bytes).unwrap();
    assert!(copy_vtt.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:30.000\n\n"));
    assert!(copy_vtt.contains("00:00:31.000 --> 00:00:34.000\nSeeked"));

    // 4. Multi-paragraph ASS `\N\N` cues parse directly into PARSED_SUBTITLE_CACHE without splitting.
    let ass_path = dir.path().join("multi.ass");
    tokio::fs::write(
        &ass_path,
        "[Events]\nDialogue: 0,0:00:30.50,0:00:32.50,Default,,0,0,0,,Para one\\N\\NPara two\n",
    )
    .await
    .unwrap();
    let (ass_hls_bytes, _) =
        read_subtitle_payload(ass_path.to_str().unwrap(), SubtitleRequest::Hls(hls_win))
            .await
            .unwrap();
    let ass_hls_vtt = String::from_utf8(ass_hls_bytes).unwrap();
    assert!(ass_hls_vtt.contains("00:00:30.500 --> 00:00:32.500\nPara one\nPara two\n\n"));
}

#[test]
fn subtitle_window_copy_timestamps_keeps_original_clock() {
    let input = b"WEBVTT\n\n00:59.000 --> 01:00.000\nbefore\n\n01:20.410 --> 01:21.620\nkept\n";
    let output = apply_subtitle_window(
        input.to_vec(),
        "vtt",
        SubtitleWindow {
            start_ticks: Some(800_000_000),
            end_ticks: None,
            copy_timestamps: true,
            ..Default::default()
        },
    );
    let output = String::from_utf8(output).unwrap();

    assert!(!output.contains("before"));
    assert!(output.contains("01:20.410 --> 01:21.620"));
}

#[test]
fn only_path_backed_subtitles_are_deletable() {
    let streams = json!([
        {"Index": 2, "Type": "Subtitle", "Codec": "subrip"},
        {
            "Index": 3,
            "Type": "Subtitle",
            "Codec": "subrip",
            "Path": "/tmp/external.srt"
        },
    ]);

    let streams = streams.as_array().unwrap();
    assert!(external_subtitle_path(streams, 2).is_none());
    assert_eq!(
        external_subtitle_path(streams, 3)
            .map(|(_, path)| path)
            .as_deref(),
        Some(std::path::Path::new("/tmp/external.srt"))
    );
    assert!(external_subtitle_path(streams, 99).is_none());
}

#[test]
fn remote_subtitle_ids_must_use_numeric_provider_file_ids() {
    for subtitle_id in ["123", "opensubtitles:456", "opensubtitles-xmlrpc:789"] {
        assert!(valid_remote_subtitle_id(subtitle_id));
    }
    for subtitle_id in [
        "",
        "not-valid",
        "opensubtitles:abc",
        "opensubtitles-xmlrpc:abc",
        "other:123",
    ] {
        assert!(!valid_remote_subtitle_id(subtitle_id));
    }
}

#[test]
fn unavailable_remote_subtitle_error_matches_reference_emby() {
    match unavailable_remote_subtitle_error() {
        AppError::PlainText { status, message } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(message, "Index was outside the bounds of the array.");
        }
        error => panic!("unexpected remote subtitle error: {error:?}"),
    }
}

#[tokio::test]
async fn read_subtitle_payload_converts_ass_to_webvtt() {
    let ass_path = std::env::temp_dir().join(format!(
        "linlang-sub-test-{}.ass",
        uuid::Uuid::new_v4().simple()
    ));
    let ass_content = "[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,{\\b1}Hello\\NWorld\n";
    tokio::fs::write(&ass_path, ass_content).await.unwrap();
    let request = SubtitleRequest::Direct {
        format: "vtt".into(),
        window: SubtitleWindow::default(),
    };
    let (bytes, mime) = read_subtitle_payload(ass_path.to_str().unwrap(), request)
        .await
        .unwrap();
    let _ = tokio::fs::remove_file(&ass_path).await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(mime, "text/vtt");
    assert!(
        text.starts_with("WEBVTT"),
        "ASS requested as .vtt must be converted to WebVTT, got: {text}"
    );
    assert!(text.contains("00:00:01.000 --> 00:00:03.500"));
    assert!(text.contains("Hello\nWorld"));
}

#[test]
fn subtitle_window_handles_utf8_bom_and_cr_line_endings() {
    let input = "\u{feff}00:59.000 --> 01:00.000\rbefore\r\r01:20.500 --> 01:21.500\rkept\r";
    let output = apply_subtitle_window(
        input.as_bytes().to_vec(),
        "vtt",
        SubtitleWindow {
            start_ticks: Some(800_000_000),
            end_ticks: None,
            copy_timestamps: false,
            ..Default::default()
        },
    );
    let text = String::from_utf8(output).unwrap();
    assert!(
        !text.contains("before"),
        "BOM/CR cue before window must be dropped: {text:?}"
    );
    assert!(
        text.contains("00:00.500 --> 00:01.500"),
        "CR-separated cue inside window must be rebased: {text:?}"
    );
    assert!(text.contains("kept"));
}

fn test_api_state_for_subtitles(cache_dir: std::path::PathBuf) -> ApiState {
    let config = emby_core::config::AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: std::path::PathBuf::from("/nonexistent/ffmpeg"),
        ffprobe_path: std::path::PathBuf::from("/nonexistent/ffprobe"),
        transcode_dir: cache_dir.join("transcodes"),
        cache_dir,
        config_dir: std::env::temp_dir(),
        data_dir: std::env::temp_dir(),
        server_id: "subtitle-gate-test".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    let transcode = emby_media::transcode::TranscodeManager::new(
        config.ffmpeg_path.clone(),
        config.transcode_dir.clone(),
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = emby_core::state::AppState::new(pool, config, tx, None);
    ApiState::new(app, std::sync::Arc::new(transcode))
}

fn test_media_row(path: &str, strm_target: Option<&str>) -> emby_db::models::MediaItemRow {
    let now = chrono::Utc::now();
    emby_db::models::MediaItemRow {
        id: 42,
        entity_id: 42,
        presentation_id: 42,
        guid: None,
        etag: None,
        name: "Test".into(),
        original_title: None,
        sort_name: None,
        r#type: "Movie".into(),
        parent_id: None,
        series_id: None,
        season_id: None,
        index_number: None,
        parent_index_number: None,
        production_year: None,
        community_rating: None,
        official_rating: None,
        date_created: now,
        date_modified: Some(now),
        premiere_date: None,
        end_date: None,
        run_time_ticks: None,
        is_folder: false,
        path: Some(path.into()),
        library_id: 1,
        overview: None,
        tagline: None,
        video_codec: None,
        audio_codec: None,
        width: None,
        height: None,
        average_frame_rate: None,
        container: Some("mkv".into()),
        size: Some(1024),
        media_source_run_time_ticks: None,
        media_sources: json!([]),
        media_streams: json!([]),
        provider_ids: json!({}),
        image_tags: json!({}),
        backdrop_image_tags: json!([]),
        people: json!([]),
        genres: json!([]),
        studios: json!([]),
        tags: json!([]),
        chapters: json!([]),
        external_urls: json!([]),
        remote_trailers: json!([]),
        locked_fields: json!([]),
        extra_data: json!({}),
        is_locked: false,
        tmdb_collection_id: None,
        tmdb_collection_name: None,
        strm_target: strm_target.map(str::to_owned),
        intro_start_ticks: None,
        intro_end_ticks: None,
        credits_start_ticks: None,
    }
}

#[tokio::test]
async fn embedded_subtitle_and_attachment_extraction_default_off_and_block_remote_strm() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_api_state_for_subtitles(dir.path().to_path_buf());
    let local_row = test_media_row("/media/local.mkv", None);
    let remote_row = test_media_row("/media/remote.strm", Some("https://cdn.example/movie.mkv"));

    // 1. Default off blocks even local embedded extraction without touching cache/ffmpeg.
    assert!(matches!(
        extract_embedded_subtitle_to_cache(&state, &local_row, 2, "srt").await,
        Err(AppError::NotFound(msg)) if msg.contains("disabled")
    ));
    assert!(matches!(
        extract_attachment_to_cache(&state, &local_row, 3, "font.ttf").await,
        Err(AppError::NotFound(msg)) if msg.contains("disabled")
    ));
    assert!(!dir.path().join("subtitles").exists());
    assert!(!dir.path().join("attachments").exists());

    // 2. Even when globally enabled for local disks, remote STRM URLs remain isolated.
    {
        let mut rt = state.runtime_config.write().await;
        rt.enable_subtitle_extraction = true;
        rt.enable_on_the_fly_attachment_extraction = true;
    }
    assert!(matches!(
        extract_embedded_subtitle_to_cache(&state, &remote_row, 2, "srt").await,
        Err(AppError::NotFound(msg)) if msg.contains("remote")
    ));
    assert!(matches!(
        extract_attachment_to_cache(&state, &remote_row, 3, "font.ttf").await,
        Err(AppError::NotFound(msg)) if msg.contains("remote")
    ));
    assert!(!dir.path().join("subtitles").exists());
    assert!(!dir.path().join("attachments").exists());

    // 3. CloudDrive2 mounts and scoped 302 direct-link paths are blocked on cache miss,
    //    while pre-existing cached subtitles remain readable.
    state
        .clouddrive
        .reconfigure(emby_clouddrive::CloudDriveConfig {
            cloud_drive_url: "http://127.0.0.1:19798".into(),
            api_token: "tok".into(),
            path_prefix_overrides: "/CloudNAS=>/mnt/cd2".into(),
            ..Default::default()
        });
    let cd_row = test_media_row("/mnt/cd2/115/Movie.mkv", None);
    assert!(matches!(
        extract_embedded_subtitle_to_cache(&state, &cd_row, 2, "vtt").await,
        Err(AppError::NotFound(msg)) if msg.contains("CloudDrive2")
    ));
    assert!(!dir.path().join("subtitles").exists());

    let pre_cached = dir.path().join("subtitles/42/embedded-2.vtt");
    tokio::fs::create_dir_all(pre_cached.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(&pre_cached, b"WEBVTT\n\n").await.unwrap();
    assert_eq!(
        extract_embedded_subtitle_to_cache(&state, &cd_row, 2, "vtt")
            .await
            .unwrap(),
        pre_cached
    );
}
