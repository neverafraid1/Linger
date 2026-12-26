use super::{
    available_type_options_for_content_type, config_section_defaults, config_section_setting_key,
    config_value_matches_default, default_library_options, effective_library_options,
    endpoint_info, normalize_mac_address, resolve_client_ip_with_networks,
    resolved_hardware_acceleration_setting, scan_log_lines_from_reader,
    server_feature_denied_message, stage_bounded_i64,
};
use crate::routes::access::resolve_client_ip;
use axum::http::{HeaderMap, HeaderValue};
use emby_core::error::AppError;
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

#[test]
fn effective_library_options_hydrates_legacy_partial_options() {
    let options = effective_library_options(&json!({ "EnableRealtimeMonitor": false }), "movies");

    assert_eq!(options["EnableRealtimeMonitor"], false);
    assert_eq!(options["TypeOptions"][0]["Type"], "Movie");
    assert_eq!(
        options["TypeOptions"][0]["ImageFetchers"],
        json!(["TheMovieDb"])
    );
}

#[test]
fn default_library_options_match_emby_empty_image_rule() {
    let options = default_library_options("tvshows");

    assert_eq!(options["PreferredMetadataLanguage"], json!("zh-CN"));
    assert_eq!(options["TypeOptions"][0]["ImageOptions"], json!([]));
    assert_eq!(
        options["TypeOptions"][2]["ImageFetchers"],
        json!(["TheMovieDb", "Image Capture"])
    );
}

#[test]
fn hardware_acceleration_setting_resolves_explicit_and_legacy_values() {
    assert_eq!(
        resolved_hardware_acceleration_setting(&HashMap::new()),
        "none"
    );
    assert_eq!(
        resolved_hardware_acceleration_setting(&HashMap::from([(
            "configuration_section_Encoding_EnableHardwareEncoding".into(),
            "true".into()
        )])),
        "auto"
    );
    assert_eq!(
        resolved_hardware_acceleration_setting(&HashMap::from([
            ("hardware_acceleration".into(), "vaapi".into()),
            (
                "configuration_section_Encoding_EnableHardwareEncoding".into(),
                "false".into()
            )
        ])),
        "vaapi"
    );
}

#[test]
fn bounded_settings_stage_only_valid_integers() {
    let mut updates = Vec::new();
    for body in [json!({}), json!({"Limit": "10"}), json!({"Limit": 1.5})] {
        assert!(matches!(
            stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
            Ok(None)
        ));
    }
    for value in [0, 91] {
        let body = json!({"Limit": value});
        assert!(matches!(
            stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
            Err(AppError::ValidationError(message))
                if message == "Limit must be between 1 and 90"
        ));
    }
    assert!(updates.is_empty());
    for value in [1_i64, 90] {
        let body = json!({"Limit": value});
        assert!(matches!(
            stage_bounded_i64(&body, &mut updates, "limit", "Limit", 1, 90),
            Ok(Some(staged)) if staged == value
        ));
    }
    assert_eq!(
        updates,
        vec![
            ("limit", Some("1".to_string())),
            ("limit", Some("90".to_string())),
        ]
    );
}

#[test]
fn configuration_sections_expose_only_known_emby_sections_and_types() {
    let metadata = config_section_defaults("Metadata").unwrap();
    let encoding = config_section_defaults("Encoding").unwrap();

    assert_eq!(metadata["UseFileCreationTimeForDateAdded"], true);
    assert_eq!(encoding["CodecConfigurations"], json!([]));
    assert_eq!(encoding["EnableHardwareEncoding"], false);
    assert!(config_section_defaults("Playback").is_none());
    assert!(config_value_matches_default(
        &encoding["H264Crf"],
        &json!(18)
    ));
    assert!(!config_value_matches_default(
        &encoding["H264Crf"],
        &json!("18")
    ));
    assert_eq!(
        config_section_setting_key("Encoding", "H264Crf"),
        "configuration_section_Encoding_H264Crf"
    );
}

#[test]
fn endpoint_info_uses_exact_emby_shape_and_connection_scope() {
    let loopback = endpoint_info(Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), &[]);
    assert_eq!(loopback, json!({ "IsLocal": true, "IsInNetwork": true }));

    let remote = endpoint_info(Some("8.8.8.8".parse().unwrap()), &[]);
    assert_eq!(remote, json!({ "IsLocal": false, "IsInNetwork": false }));

    let configured = endpoint_info(
        Some("203.0.113.12".parse().unwrap()),
        &["203.0.113.0/24".into()],
    );
    assert_eq!(configured, json!({ "IsLocal": false, "IsInNetwork": true }));
}

#[test]
fn endpoint_info_preserves_address_family() -> Result<(), std::net::AddrParseError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("::ffff:127.0.0.1"),
    );
    let peer = Some("::ffff:203.0.113.9".parse()?);
    let mapped_subnet = ["::ffff:203.0.113.0/120".into()];
    assert_eq!(resolve_client_ip(&headers, peer, true), peer);
    let forwarded = resolve_client_ip_with_networks(&headers, peer, true, &mapped_subnet);
    let mapped = resolve_client_ip(&headers, peer, false);
    let ipv4 = Some("203.0.113.9".parse()?);
    let mapped_host = ["::ffff:203.0.113.9".into()];
    let outside = json!({ "IsLocal": false, "IsInNetwork": false });
    let inside = json!({ "IsLocal": false, "IsInNetwork": true });

    assert_eq!(forwarded, Some("::ffff:127.0.0.1".parse()?));
    assert_eq!(endpoint_info(forwarded, &[]), outside);
    assert_eq!(endpoint_info(ipv4, &mapped_subnet), outside);
    assert_eq!(endpoint_info(mapped, &mapped_subnet), inside);
    assert_eq!(endpoint_info(mapped, &["::/0".into()]), inside);
    assert_eq!(endpoint_info(mapped, &["203.0.113.0/24".into()]), outside);
    assert_eq!(endpoint_info(mapped, &mapped_host), inside);
    assert_eq!(endpoint_info(ipv4, &mapped_host), outside);
    Ok(())
}

#[test]
fn server_feature_denial_matches_emby_plain_text_wording() {
    assert_eq!(
        server_feature_denied_message("compat-user", "ManageServer"),
        "User compat-user does not have access to ManageServer feature."
    );
}

#[test]
fn wake_on_lan_mac_addresses_match_emby_normalization() {
    assert_eq!(
        normalize_mac_address("a8:5e:45:10:2b:3c"),
        Some("A85E45102B3C".into())
    );
    assert_eq!(
        normalize_mac_address(" A8-5E-45-10-2B-3C\\n"),
        Some("A85E45102B3C".into())
    );
    assert_eq!(normalize_mac_address("00:00:00:00:00:00"), None);
    assert_eq!(normalize_mac_address("not-a-mac"), None);
}

#[test]
fn available_library_options_expose_bangumi_disabled_by_default() {
    let has_disabled_bangumi = |fetchers: &serde_json::Value| {
        fetchers.as_array().is_some_and(|list| {
            list.iter()
                .any(|p| p["Name"] == "Bangumi" && p["DefaultEnabled"] == false)
        })
    };

    let tv_types = available_type_options_for_content_type("tvshows");
    assert_eq!(tv_types.len(), 3);
    for (idx, expect_image) in [(0, true), (1, true), (2, false)] {
        assert!(has_disabled_bangumi(&tv_types[idx]["MetadataFetchers"]));
        assert_eq!(
            has_disabled_bangumi(&tv_types[idx]["ImageFetchers"]),
            expect_image
        );
    }

    let movie_types = available_type_options_for_content_type("movies");
    assert_eq!(movie_types.len(), 1);
    assert!(has_disabled_bangumi(&movie_types[0]["MetadataFetchers"]));
    assert!(has_disabled_bangumi(&movie_types[0]["ImageFetchers"]));

    for content_type in ["movies", "tvshows"] {
        assert!(
            !default_library_options(content_type)
                .to_string()
                .contains("Bangumi")
        );
    }
}

#[tokio::test]
async fn scan_log_lines_reuses_byte_buffer_and_converts_only_requested_window() {
    let payload = b"line-0\nline-1\r\nline-2\xff\nline-3";
    let (empty, count_only) = scan_log_lines_from_reader(&payload[..], "test.log", 0, 0)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(count_only, 4);

    let (window, total) = scan_log_lines_from_reader(&payload[..], "test.log", 1, 2)
        .await
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        window,
        vec!["line-1".to_string(), "line-2\u{fffd}".to_string()]
    );

    let (tail, total_tail) = scan_log_lines_from_reader(&payload[..], "test.log", 3, 10)
        .await
        .unwrap();
    assert_eq!(total_tail, 4);
    assert_eq!(tail, vec!["line-3".to_string()]);
}

#[test]
fn linux_os_display_name_includes_kernel_distro_and_point_release() {
    use super::format_linux_os_display_name;
    let trixie = r#"
PRETTY_NAME="Debian GNU/Linux 13 (trixie)"
NAME="Debian GNU/Linux"
VERSION_ID="13"
DEBIAN_VERSION_FULL=13.8
ID=debian
"#;
    assert_eq!(
        format_linux_os_display_name(Some(trixie), None, Some("6.18.15\n")),
        "Linux 6.18.15 · Debian GNU/Linux 13.8 (trixie)"
    );

    let ubuntu = r#"
PRETTY_NAME="Ubuntu 24.04.2 LTS"
NAME="Ubuntu"
VERSION_ID="24.04"
"#;
    assert_eq!(
        format_linux_os_display_name(Some(ubuntu), None, Some("6.8.0-51-generic")),
        "Linux 6.8.0-51-generic · Ubuntu 24.04.2 LTS"
    );

    assert_eq!(
        format_linux_os_display_name(None, None, Some("6.12.1")),
        "Linux 6.12.1"
    );
    assert_eq!(format_linux_os_display_name(None, None, None), "Linux");
}

#[tokio::test]
async fn live_operating_system_display_name_is_never_unix() {
    assert!(
        !super::operating_system_display_name()
            .await
            .eq_ignore_ascii_case("Unix")
    );
}
