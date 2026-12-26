use super::*;

#[tokio::test]
async fn hls_playlist_refresh_and_segment_fetch_with_media_source_id_avoid_db_queries() {
    use axum::body::to_bytes;
    use tower::ServiceExt;

    let root = std::env::temp_dir().join(format!("linlang-hls-zero-db-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let config = emby_core::config::AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "/bin/true".into(),
        ffprobe_path: "/bin/true".into(),
        transcode_dir: root.clone(),
        cache_dir: root.clone(),
        config_dir: root.clone(),
        data_dir: root.clone(),
        server_id: "hls-zero-db".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    pool.close().await;
    let tm = std::sync::Arc::new(emby_media::transcode::TranscodeManager::new(
        &config.ffmpeg_path,
        &config.transcode_dir,
    ));
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app_state, _, _) = emby_core::state::AppState::new(pool, config, tx, None);
    let state = ApiState::new(app_state, std::sync::Arc::clone(&tm));

    let user_id = uuid::Uuid::new_v4();
    let auth = AuthenticatedUser {
        user_id,
        user_name: Some("alice".into()),
        is_admin: false,
        is_api_key: false,
        device_id: "phone".into(),
        client_name: Some("Emby".into()),
        token: "tok".into(),
        session_id: "sess".into(),
    };
    // Pre-populate cached user policy & software encoder settings (steady-state after first request).
    state
        .cache_user_policy(
            user_id,
            json!({
                "EnableMediaPlayback": true,
                "EnableVideoPlaybackTranscoding": true,
                "EnableAudioPlaybackTranscoding": true,
            }),
        )
        .await;
    let default_h264 = configured_software_encoder_settings(&state, "h264")
        .await
        .unwrap();
    state.software_encoder_settings.insert(
        "V-E-libx264",
        (state.global_cache_epoch(), default_h264.clone()),
    );

    let mut params = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        play_session_id: Some("ps-hot".into()),
        hls_timestamp_map: Some(0),
        ..Default::default()
    };
    default_h264.apply_to(&mut params);

    let request_meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: "42".into(),
        media_source_id: Some("mediasource_99".into()),
        access_epoch: state.visible_library_ids_epoch(),
        catalog_epoch: state.media_read_cache_epoch(),
    };
    let mut handle = tm
        .start_hls(
            params,
            "ps-hot".into(),
            "phone".into(),
            "99".into(),
            user_id.to_string(),
            request_meta,
        )
        .await
        .unwrap();
    let _ = handle.exit_rx.wait_for(|done| *done).await;

    let output_dir = handle.playlist_path.parent().unwrap().to_path_buf();
    let storage_id = output_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let seg_name = format!("{storage_id}_00000.ts");
    tokio::fs::write(
        &handle.playlist_path,
        format!("#EXTM3U\n#EXTINF:3.0,\n{seg_name}\n#EXT-X-ENDLIST\n"),
    )
    .await
    .unwrap();
    tokio::fs::write(output_dir.join(&seg_name), b"ts-bytes")
        .await
        .unwrap();

    let routes = router().with_state(state.clone()).layer(Extension(auth));

    // 1) Repeated `main.m3u8` refresh reuses the session with 0 DB queries.
    let req = axum::http::Request::get(
        "/Videos/42/main.m3u8?PlaySessionId=ps-hot&MediaSourceId=mediasource_99&VideoCodec=h264&AudioCodec=aac",
    )
    .body(Body::empty())
    .unwrap();
    let resp = routes.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(resp.into_body(), 4096).await.unwrap().to_vec()).unwrap();
    assert!(body.contains(&format!("hls1/main/{seg_name}")));

    // A fast-path miss for a different URL binding must stop before the closed
    // pool is queried. The real session must still serve its next segment.
    for url in [
        format!("/Videos/43/hls1/main/{seg_name}"),
        format!("/Videos/0/hls1/main/{seg_name}"),
        format!("/Videos/invalid/hls1/main/{seg_name}"),
        format!("/Videos/9223372036854775808/hls1/main/{seg_name}"),
        format!("/Videos/43/hls1/main/{seg_name}?MediaSourceId=mediasource_99"),
        format!("/Videos/42/hls1/main/{seg_name}?MediaSourceId=mediasource_43"),
        format!("/Videos/invalid/hls1/main/{seg_name}?MediaSourceId=mediasource_43"),
        format!("/Videos/43/{storage_id}_00000/stream.ts"),
    ] {
        let req = axum::http::Request::get(url).body(Body::empty()).unwrap();
        let response = routes.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(&bytes[..], b"Segment not found");
        assert!(tm.has_hls_session("ps-hot"));
    }

    // 2) `.ts` segment fetch with `MediaSourceId` resolves in memory with 0 DB queries.
    let seg_req = axum::http::Request::get(format!(
        "/Videos/42/hls1/main/{seg_name}?MediaSourceId=mediasource_99"
    ))
    .body(Body::empty())
    .unwrap();
    let seg_resp = routes.clone().oneshot(seg_req).await.unwrap();
    assert_eq!(seg_resp.status(), StatusCode::OK);
    assert_eq!(seg_resp.headers()[header::CONTENT_LENGTH], "8");
    let seg_bytes = to_bytes(seg_resp.into_body(), 4096).await.unwrap();
    assert_eq!(&seg_bytes[..], b"ts-bytes");

    // A failed DB lookup during revalidation is not an authorization denial.
    state.invalidate_user_authorization_cache(user_id).await;
    let req = axum::http::Request::get(format!("/Videos/99/hls1/main/{seg_name}"))
        .body(Body::empty())
        .unwrap();
    let response = routes.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(tm.has_hls_session("ps-hot"));

    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[tokio::test]
async fn opt_in_hw_transcode_software_fallback_recovers_direct_stream_and_hls() {
    use axum::body::to_bytes;
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!("linlang-hw-fb-api-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let fake_ffmpeg = root.join("fake-ffmpeg.sh");
    let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *vaapi*|*qsv*|*cuda*|*nvenc*)
      echo "simulated hardware encoder failure" >&2
      exit 1
      ;;
  esac
done
# Last argument is either pipe:1 (direct stream) or <dir>/<storage>.m3u8 (HLS).
for last in "$@"; do :; done
case "$last" in
  *.m3u8)
    printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-ENDLIST\n' > "$last"
    exit 0
    ;;
  *)
    printf 'software-stream-ok'
    exit 0
    ;;
esac
"#;
    tokio::fs::write(&fake_ffmpeg, script).await.unwrap();
    let mut perms = tokio::fs::metadata(&fake_ffmpeg)
        .await
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    tokio::fs::set_permissions(&fake_ffmpeg, perms)
        .await
        .unwrap();

    let tm = emby_media::transcode::TranscodeManager::new(&fake_ffmpeg, &root);
    let auth = hls_auth();

    // 1. Direct stream: disabled -> no fallback (empty body); enabled -> falls back once to software.
    let direct_hw = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        container: "mp4".into(),
        hw_accel: Some(emby_media::hardware::HardwareAcceleration::Vaapi),
        ..Default::default()
    };
    let body_disabled = start_transcode_stream_body(
        &tm,
        direct_hw.clone(),
        "direct-off".into(),
        "dev".into(),
        "1".into(),
        None,
        false,
    )
    .await
    .unwrap();
    assert!(
        to_bytes(body_disabled, 4096).await.unwrap().is_empty(),
        "disabled fallback must not retry software transcode"
    );
    let body_enabled = start_transcode_stream_body(
        &tm,
        direct_hw,
        "direct-on".into(),
        "dev".into(),
        "1".into(),
        None,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        &to_bytes(body_enabled, 4096).await.unwrap()[..],
        b"software-stream-ok"
    );

    // 2. HLS: disabled -> 503; enabled -> retries once with software and returns 200 #EXTM3U.
    let hls_hw = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        hw_accel: Some(emby_media::hardware::HardwareAcceleration::Vaapi),
        ..Default::default()
    };
    let meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: "1".into(),
        media_source_id: None,
        access_epoch: 0,
        catalog_epoch: 0,
    };
    let resp_disabled = start_hls_playlist_with_optional_fallback(
        &tm,
        hls_hw.clone(),
        "hls-off".into(),
        "dev".into(),
        "1".into(),
        auth.user_id.to_string(),
        meta.clone(),
        &auth,
        None,
        false,
    )
    .await;
    assert_eq!(resp_disabled.status(), StatusCode::SERVICE_UNAVAILABLE);

    let resp_enabled = start_hls_playlist_with_optional_fallback(
        &tm,
        hls_hw,
        "hls-on".into(),
        "dev".into(),
        "1".into(),
        auth.user_id.to_string(),
        meta,
        &auth,
        None,
        true,
    )
    .await;
    assert_eq!(resp_enabled.status(), StatusCode::OK);
    let playlist = String::from_utf8(
        to_bytes(resp_enabled.into_body(), 4096)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(playlist.contains("#EXTM3U"));

    let _ = tokio::fs::remove_dir_all(&root).await;
}

#[tokio::test]
async fn copy_copy_remux_enforces_enable_playback_remuxing_and_head_hls_never_spawns_ffmpeg() {
    use axum::body::to_bytes;
    use tower::ServiceExt;

    let root =
        std::env::temp_dir().join(format!("linlang-remux-head-hls-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let spawn_log = root.join("ffmpeg-spawn.log");
    let sentinel_ffmpeg = root.join("sentinel-ffmpeg.sh");
    tokio::fs::write(
        &sentinel_ffmpeg,
        format!(
            "#!/bin/sh\nprintf 'x' >> '{}'\nexit 0\n",
            spawn_log.display()
        ),
    )
    .await
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = tokio::fs::metadata(&sentinel_ffmpeg)
            .await
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(&sentinel_ffmpeg, perms)
            .await
            .unwrap();
    }

    let config = emby_core::config::AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: sentinel_ffmpeg.clone(),
        ffprobe_path: "/bin/true".into(),
        transcode_dir: root.clone(),
        cache_dir: root.clone(),
        config_dir: root.clone(),
        data_dir: root.clone(),
        server_id: "remux-head-hls".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    pool.close().await;
    let tm = std::sync::Arc::new(emby_media::transcode::TranscodeManager::new(
        &config.ffmpeg_path,
        &config.transcode_dir,
    ));
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app_state, _, _) = emby_core::state::AppState::new(pool, config, tx, None);
    let state = ApiState::new(app_state, std::sync::Arc::clone(&tm));

    let user_id = uuid::Uuid::new_v4();
    let auth = AuthenticatedUser {
        user_id,
        user_name: Some("alice".into()),
        is_admin: false,
        is_api_key: false,
        device_id: "phone".into(),
        client_name: Some("Emby".into()),
        token: "tok".into(),
        session_id: "sess".into(),
    };

    // 1. `copy/copy` remux must be denied with 403 when `EnablePlaybackRemuxing == false`.
    state
        .cache_user_policy(
            user_id,
            json!({
                "EnableMediaPlayback": true,
                "EnableVideoPlaybackTranscoding": true,
                "EnableAudioPlaybackTranscoding": true,
                "EnablePlaybackRemuxing": false,
            }),
        )
        .await;
    let permissions = MediaPermissions::load(&state, auth.user_id).await.unwrap();
    let denied = transcode_policy_denial(&permissions, &state, &auth, "copy", "copy")
        .await
        .expect("copy/copy remux must be denied when EnablePlaybackRemuxing is false");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let msg =
        String::from_utf8(to_bytes(denied.into_body(), 1024).await.unwrap().to_vec()).unwrap();
    assert!(
        msg.contains("PlaybackRemuxing"),
        "unexpected message: {msg}"
    );

    // Video transcoding (`h264/copy`) remains allowed when `EnableVideoPlaybackTranscoding` is true.
    assert!(
        transcode_policy_denial(&permissions, &state, &auth, "h264", "copy")
            .await
            .is_none()
    );

    // 2. Seed an active HLS session and verify `HEAD /Videos/{id}/main.m3u8` and
    //    `HEAD /Videos/{id}/live.m3u8` never spawn FFmpeg and return `200 OK` with
    //    `application/vnd.apple.mpegurl`, `Cache-Control: no-cache`, and `Content-Length`,
    //    and that HLS segment fallback after `access_epoch` change without `MediaSourceId`
    //    enforces `EnableMediaPlayback == false` with `403 Forbidden` and cleans up the session!
    state
        .cache_user_policy(
            user_id,
            json!({
                "EnableMediaPlayback": true,
                "EnableVideoPlaybackTranscoding": true,
                "EnableAudioPlaybackTranscoding": true,
                "EnablePlaybackRemuxing": true,
            }),
        )
        .await;
    let default_h264 = configured_software_encoder_settings(&state, "h264")
        .await
        .unwrap();
    state.software_encoder_settings.insert(
        "V-E-libx264",
        (state.global_cache_epoch(), default_h264.clone()),
    );

    let mut params = TranscodeParams {
        input: "/media/movie.mkv".into(),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        container: "hls".into(),
        hls_segment_duration: Some(3),
        play_session_id: Some("ps-head".into()),
        hls_timestamp_map: Some(0),
        ..Default::default()
    };
    default_h264.apply_to(&mut params);
    let request_meta = emby_media::transcode::HlsRequestMetadata {
        requested_item_id: "42".into(),
        media_source_id: None,
        access_epoch: state.visible_library_ids_epoch(),
        catalog_epoch: state.media_read_cache_epoch(),
    };
    let mut seed_handle = tm
        .start_hls(
            params,
            "ps-head".into(),
            "phone".into(),
            "42".into(),
            user_id.to_string(),
            request_meta,
        )
        .await
        .unwrap();
    let _ = seed_handle.exit_rx.wait_for(|done| *done).await;
    assert_eq!(tokio::fs::read(&spawn_log).await.unwrap().len(), 1);

    let output_dir = seed_handle.playlist_path.parent().unwrap().to_path_buf();
    let storage_id = output_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let seg_name = format!("{storage_id}_00000.ts");
    tokio::fs::write(
        &seed_handle.playlist_path,
        format!("#EXTM3U\n#EXTINF:3.0,\n{seg_name}\n#EXT-X-ENDLIST\n"),
    )
    .await
    .unwrap();
    tokio::fs::write(output_dir.join(&seg_name), b"ts-bytes")
        .await
        .unwrap();

    let routes = router()
        .with_state(state.clone())
        .layer(Extension(auth.clone()));

    for endpoint in ["main.m3u8", "live.m3u8"] {
        let head_req = axum::http::Request::head(format!(
            "/Videos/42/{endpoint}?PlaySessionId=ps-head&VideoCodec=h264&AudioCodec=aac"
        ))
        .body(Body::empty())
        .unwrap();
        let head_resp = routes.clone().oneshot(head_req).await.unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(
            head_resp.headers()[header::CONTENT_TYPE],
            "application/vnd.apple.mpegurl"
        );
        assert_eq!(head_resp.headers()[header::CACHE_CONTROL], "no-cache");
        assert!(head_resp.headers().contains_key(header::CONTENT_LENGTH));
        assert!(
            to_bytes(head_resp.into_body(), 4096)
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        tokio::fs::read(&spawn_log).await.unwrap().len(),
        1,
        "HEAD on main.m3u8/live.m3u8 must never spawn FFmpeg"
    );

    // 3. Advance `visible_library_ids_epoch` by revoking `EnableMediaPlayback` and fetch segment
    //    WITHOUT `MediaSourceId`: fallback must deny with 403 and clean up the HLS session!
    state.invalidate_user_authorization_cache(user_id).await;
    state
        .cache_user_policy(
            user_id,
            json!({
                "EnableMediaPlayback": false,
            }),
        )
        .await;
    let mismatch = axum::http::Request::get(format!("/Videos/43/hls1/main/{seg_name}"))
        .body(Body::empty())
        .unwrap();
    let response = routes.clone().oneshot(mismatch).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(tm.has_hls_session("ps-head"));

    let seg_req = axum::http::Request::get(format!("/Videos/42/hls1/main/{seg_name}"))
        .body(Body::empty())
        .unwrap();
    let seg_resp = routes.oneshot(seg_req).await.unwrap();
    assert_eq!(seg_resp.status(), StatusCode::FORBIDDEN);
    assert!(
        !tm.has_hls_session("ps-head"),
        "revoked HLS session must be cleaned up on segment access denial"
    );

    let _ = tokio::fs::remove_dir_all(&root).await;
}
