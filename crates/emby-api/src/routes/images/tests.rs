use super::*;
use image::GenericImageView;

#[test]
fn only_backdrops_expose_an_image_index_in_image_info() {
    assert!(image_info_includes_index("Backdrop"));
    assert!(image_info_includes_index("backdrop"));
    assert!(!image_info_includes_index("Primary"));
    assert!(!image_info_includes_index("Logo"));
}

#[test]
fn missing_item_primary_matches_reference_emby_status() {
    let response = missing_image_response("0", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_item_backdrop_matches_reference_emby_status() {
    let response = missing_image_response("0", "Backdrop", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_library_primary_is_not_treated_as_an_item_error() {
    let response = missing_image_response("0", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_season_primary_matches_reference_emby_not_found() {
    let response =
        missing_owned_image_response_for_type("Item", Some("Season"), "393913", "Primary", true);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn missing_episode_primary_keeps_reference_emby_null_response() {
    let response =
        missing_owned_image_response_for_type("Item", Some("Episode"), "347977", "Primary", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn missing_collection_primary_keeps_reference_emby_null_response() {
    let response = missing_owned_image_response_for_type("Collection", None, "0", "Primary", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

fn test_jpeg(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([(x % 255) as u8, (y % 255) as u8, 128])
    });
    let mut output = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 90)
        .encode_image(&image::DynamicImage::ImageRgb8(image))
        .unwrap();
    output
}

fn render_test_state(root: &FsPath) -> ApiState {
    use emby_core::{config::AppConfig, state::AppState};
    use emby_media::transcode::TranscodeManager;
    use std::sync::Arc;

    let config = AppConfig {
        database_url: "postgres://localhost/unused".into(),
        database_max_connections: 1,
        redis_url: None,
        redis_key_prefix: "test".into(),
        server_host: "127.0.0.1".into(),
        server_port: 0,
        ffmpeg_path: "ffmpeg".into(),
        ffprobe_path: "ffprobe".into(),
        transcode_dir: root.into(),
        cache_dir: root.into(),
        config_dir: root.into(),
        data_dir: root.into(),
        server_id: "render-test".into(),
        web_dir: None,
    };
    let pool = emby_db::PgPool::connect_lazy(&config.database_url).unwrap();
    let transcode = TranscodeManager::new(config.ffmpeg_path.clone(), config.transcode_dir.clone());
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (app, _, _) = AppState::new(pool, config, tx, None);
    ApiState::new(app, Arc::new(transcode))
}

#[tokio::test]
async fn cancelled_request_keeps_permit_until_blocking_render_finishes() {
    use std::time::Duration;
    use tokio::sync::oneshot;

    let root = tempfile::tempdir().unwrap();
    let state = render_test_state(root.path());
    state.set_image_render_concurrency(1);
    let permit = state.acquire_image_render_permit().await.unwrap();
    let path = root.path().join("rendered.jpg");
    let (started, entered) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    let (finished, mut completion) = oneshot::channel();
    let request = tokio::spawn(async move {
        render_and_cache(permit, &path, move || {
            started.send(()).unwrap();
            paused.blocking_recv().unwrap();
            let query = ImageQuery {
                width: Some(8),
                ..Default::default()
            };
            let result = render_image_bytes(test_jpeg(16, 16), "image/jpeg", &query);
            finished.send(result.is_ok()).unwrap();
            result
        })
        .await
    });
    entered.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    // Poll the competing request while the blocking worker is still paused.
    let next = state.acquire_image_render_permit();
    tokio::pin!(next);
    assert!(futures_util::poll!(next.as_mut()).is_pending());
    resume.send(()).unwrap();
    let _next_permit = tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .unwrap()
        .unwrap();
    assert!(completion.try_recv().unwrap());
}

#[test]
fn cancelled_validation_keeps_permit_until_blocking_decode_finishes() {
    use emby_app::image_store::ImageStoreContext;
    use std::time::Duration;
    use tokio::sync::oneshot;

    let root = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let state = render_test_state(root.path());
        state.set_image_render_concurrency(1);
        let body = test_jpeg(16, 16);
        // Hold the sole blocking thread so the real validation task cannot
        // finish before its caller is cancelled, regardless of image size.
        let (started, entered) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            paused.blocking_recv().unwrap();
        });
        entered.await.unwrap();
        let mut validation = Box::pin(state.validate_image(&body));
        assert!(futures_util::poll!(validation.as_mut()).is_pending());
        drop(validation);

        let next = state.acquire_image_render_permit();
        tokio::pin!(next);
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        resume.send(()).unwrap();
        worker.await.unwrap();
        let _permit = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap();
    });
}

#[test]
fn max_width_preserves_image_aspect_ratio() {
    let query = ImageQuery {
        max_width: Some(100),
        ..Default::default()
    };
    let (rendered, mime) = render_image_bytes(test_jpeg(640, 360), "image/jpeg", &query).unwrap();
    let decoded = image::load_from_memory(&rendered).unwrap();
    assert_eq!(mime, "image/jpeg");
    assert_eq!(decoded.dimensions(), (100, 56));
}

#[test]
fn width_and_height_fill_the_requested_output_box() {
    let query = ImageQuery {
        width: Some(100),
        height: Some(50),
        ..Default::default()
    };
    let (rendered, _) = render_image_bytes(test_jpeg(640, 360), "image/jpeg", &query).unwrap();
    assert_eq!(
        image::load_from_memory(&rendered).unwrap().dimensions(),
        (100, 50)
    );
}

#[test]
fn requested_format_controls_image_mime_and_encoding() {
    let query = ImageQuery {
        max_width: Some(100),
        format: Some("png".into()),
        ..Default::default()
    };
    let (rendered, mime) = render_image_bytes(test_jpeg(640, 360), "image/jpeg", &query).unwrap();
    let decoded = image::load_from_memory(&rendered).unwrap();
    assert_eq!(mime, "image/png");
    assert_eq!(decoded.dimensions(), (100, 56));
}

#[test]
fn zero_dimensions_and_unknown_format_leave_the_original_image_untouched() {
    let source = test_jpeg(640, 360);
    let query = ImageQuery {
        max_width: Some(0),
        width: Some(0),
        quality: Some(0),
        format: Some("not-a-format".into()),
        ..Default::default()
    };
    let (rendered, mime) = render_image_bytes(source.clone(), "image/jpeg", &query).unwrap();
    assert_eq!(rendered, source);
    assert_eq!(mime, "image/jpeg");
}

#[test]
fn if_none_match_uses_emby_style_quoted_etag_and_returns_not_modified() {
    let mut headers = HeaderMap::new();
    headers.insert(header::IF_NONE_MATCH, "\"image-tag\"".parse().unwrap());
    let response = not_modified_image_response(&headers, "image-tag").unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        response.headers().get(header::ETAG).unwrap(),
        "\"image-tag\""
    );
}

#[test]
fn image_query_accepts_emby_case_insensitive_parameter_spellings() {
    for query in [
        "MaxHeight=48&Quality=80",
        "maxHeight=48&quality=80",
        "maxheight=48&QUALITY=80",
    ] {
        let parsed: ImageQuery = serde_urlencoded::from_str(query).unwrap();
        assert_eq!(parsed.max_height, Some(48));
        assert_eq!(parsed.quality, Some(80));
    }
}

#[test]
fn remote_image_ip_filter_blocks_local_and_reserved_networks() {
    for address in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.1.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "192.0.2.1",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(
            validate_remote_ip(address.parse().unwrap()).is_err(),
            "{address} must be rejected"
        );
    }
}

#[test]
fn remote_image_ip_filter_accepts_public_addresses() {
    for address in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        assert!(
            validate_remote_ip(address.parse().unwrap()).is_ok(),
            "{address} must be accepted"
        );
    }
}

#[tokio::test]
async fn remote_image_url_validator_rejects_private_ipv6_literals_even_with_proxy() {
    for raw in [
        "http://[::1]/poster.jpg",
        "http://[::ffff:127.0.0.1]/poster.jpg",
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://[fe80::1]/poster.jpg",
        "http://[fd00::1]/poster.jpg",
        "http://127.0.0.1/poster.jpg",
        "http://169.254.169.254/latest/meta-data/",
    ] {
        let url = reqwest::Url::parse(raw).unwrap();
        assert!(
            validate_remote_image_url(&url, true).await.is_err(),
            "{raw} must be rejected even when HTTP proxy is configured"
        );
        assert!(
            validate_remote_image_url(&url, false).await.is_err(),
            "{raw} must be rejected without HTTP proxy"
        );
    }
}

#[test]
fn proxied_remote_image_rejects_svg_html_and_sets_nosniff_for_raster_images() {
    let svg = build_proxied_image_response(b"<svg onload=alert(1)></svg>".to_vec());
    assert_eq!(svg.status(), StatusCode::BAD_REQUEST);

    let html = build_proxied_image_response(b"<html><body>oops</body></html>".to_vec());
    assert_eq!(html.status(), StatusCode::BAD_REQUEST);

    let png_ok = build_proxied_image_response(b"\x89PNG\r\n\x1a\nrest".to_vec());
    assert_eq!(png_ok.status(), StatusCode::OK);
    assert_eq!(
        png_ok.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        png_ok
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );

    assert_eq!(canonical_image_type("primary"), "Primary");
    assert_eq!(canonical_image_type("LOGO"), "Logo");
    assert_eq!(canonical_image_type("backdrop"), "Backdrop");
}
