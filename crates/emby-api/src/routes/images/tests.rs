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
