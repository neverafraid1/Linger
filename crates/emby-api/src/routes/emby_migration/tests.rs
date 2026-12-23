use super::*;

#[test]
fn path_mapping_uses_longest_boundary_match() {
    let mappings = validate_path_mappings(vec![
        PathMapping {
            from: "/media".into(),
            to: "/mnt".into(),
        },
        PathMapping {
            from: "/media/movies".into(),
            to: "/library/films".into(),
        },
    ])
    .unwrap();
    assert_eq!(
        remap_path("/media/movies/A/A.strm", &mappings),
        "/library/films/A/A.strm"
    );
    assert_eq!(
        remap_path("/mediabox/A.strm", &mappings),
        "/mediabox/A.strm"
    );
}

#[test]
fn imported_options_ignore_unknown_source_settings() {
    let source = SourceLibrary {
        id: "library".into(),
        guid: Some("26e9e0fc043c4d31b26778d582c4464b".into()),
        item_id: "item".into(),
        primary_image_item_id: None,
        primary_image_tag: None,
        primary_image_data_url: None,
        name: "Movies".into(),
        collection_type: "movies".into(),
        locations: vec!["/source".into()],
        library_options: json!({
            "PreferredMetadataLanguage": "zh-CN",
            "UnknownFutureEmbyOption": true,
        }),
        supported: true,
    };
    let options = imported_library_options(&source, &["/target".into()], "server");
    assert_eq!(options["PreferredMetadataLanguage"], "zh-CN");
    assert!(options.get("UnknownFutureEmbyOption").is_none());
    assert_eq!(options["PathInfos"][0]["Path"], "/target");
}

#[test]
fn person_identity_prefers_global_provider_ids() {
    assert_eq!(
        person_identity(&json!({ "Tmdb": "1892" }), "server", "42", "Actor"),
        "tmdb-person-1892"
    );
    assert_eq!(
        person_identity(&json!({ "Tvdb": "99" }), "server", "42", "Actor"),
        "tvdb-person-99"
    );
}

#[test]
fn source_library_keeps_all_identifiers_used_by_emby() {
    let library = source_library(&json!({
        "Id": "28902",
        "Guid": "26e9e0fc043c4d31b26778d582c4464b",
        "ItemId": "28902",
        "PrimaryImageItemId": "poster-owner",
        "PrimaryImageTag": "poster-tag",
        "Name": "Movies",
        "CollectionType": "movies",
        "Locations": ["/source/movies"],
        "LibraryOptions": {},
    }))
    .unwrap();
    assert_eq!(library.id, "28902");
    assert_eq!(
        library.guid.as_deref(),
        Some("26e9e0fc043c4d31b26778d582c4464b")
    );
    assert_eq!(library.item_id, "28902");
    assert_eq!(
        library.primary_image_item_id.as_deref(),
        Some("poster-owner")
    );
    assert_eq!(library.primary_image_tag.as_deref(), Some("poster-tag"));
    assert!(library.supported);
}

#[test]
fn source_boxset_library_is_selectable_without_a_media_path() {
    let library = source_library(&json!({
        "Id": "collections",
        "ItemId": "2861",
        "Name": "Collections",
        "CollectionType": "boxsets",
        "Locations": [],
        "LibraryOptions": {},
    }))
    .unwrap();
    assert_eq!(library.collection_type, "boxsets");
    assert!(library.locations.is_empty());
    assert!(library.supported);
}

#[test]
fn preview_image_is_embedded_as_a_safe_data_url() {
    let image = DownloadedImage {
        bytes: vec![0xff, 0xd8, 0xff],
        content_type: Some("image/jpeg".into()),
    };
    assert_eq!(
        preview_image_data_url(image).as_deref(),
        Some("data:image/jpeg;base64,/9j/")
    );

    let oversized = DownloadedImage {
        bytes: vec![0; MAX_PREVIEW_IMAGE_BYTES + 1],
        content_type: Some("image/jpeg".into()),
    };
    assert!(preview_image_data_url(oversized).is_none());
}

#[test]
fn placeholder_media_info_requires_positive_size_and_bitrate() {
    let placeholder = vec![json!({
        "Size": 0,
        "Bitrate": 0,
        "Container": "strm",
        "MediaStreams": []
    })];
    assert!(imported_media_info_is_incomplete(
        &json!({ "Size": 0, "Bitrate": 0 }),
        &placeholder,
    ));
    assert!(imported_media_info_is_incomplete(&json!({}), &[],));

    let known_size = vec![json!({ "Size": 1024, "Bitrate": 0 })];
    assert!(imported_media_info_is_incomplete(&json!({}), &known_size,));
    let known_bitrate = vec![json!({ "Size": 0, "Bitrate": 8_000_000 })];
    assert!(imported_media_info_is_incomplete(
        &json!({}),
        &known_bitrate,
    ));

    let missing_streams = vec![json!({ "Size": 1024, "Bitrate": 8_000_000 })];
    assert!(imported_media_info_is_incomplete(
        &json!({}),
        &missing_streams
    ));

    let complete = vec![json!({
        "Size": 1024,
        "Bitrate": 8_000_000,
        "MediaStreams": [{ "Type": "Video", "Codec": "hevc" }]
    })];
    assert!(!imported_media_info_is_incomplete(&json!({}), &complete));
}

#[test]
fn playable_stream_detection_rejects_subtitle_only_arrays() {
    assert!(!streams_have_audio_or_video(&json!([
        { "Type": "Subtitle", "Codec": "srt" }
    ])));
    assert!(streams_have_audio_or_video(&json!([
        { "Type": "Subtitle", "Codec": "srt" },
        { "Type": "Audio", "Codec": "aac" }
    ])));
}

#[test]
fn artwork_descriptors_deduplicate_primary_and_index_backdrops() {
    assert_eq!(
        image_descriptors(&json!({
            "ImageTags": { "Primary": "p", "Backdrop": "b0" },
            "BackdropImageTags": ["b0", "b1"],
            "Chapters": [{ "ImageTag": "c0" }],
        })),
        vec![
            ("Backdrop".into(), 0),
            ("Backdrop".into(), 1),
            ("Chapter".into(), 0),
            ("Primary".into(), 0),
        ]
    );
}

#[test]
fn hierarchy_target_falls_back_to_series_and_season_number() {
    let target = Uuid::new_v4();
    let context = LibraryImportContext {
        source_series_season_targets: HashMap::from([(("source-series".into(), Some(1)), target)]),
        ..Default::default()
    };
    let source = json!({
        "Id": "source-season",
        "Type": "Season",
        "SeriesId": "source-series",
        "IndexNumber": 1,
    });

    assert_eq!(hierarchy_target(&source, &context), Some(target));
}

#[test]
fn user_folder_permissions_are_rewritten_to_linlang_guids() {
    let target = Uuid::new_v4();
    let mut policy = json!({
        "EnableAllFolders": false,
        "EnabledFolders": ["source-guid", "missing"],
        "EnableContentDeletionFromFolders": ["source-guid"],
        "BlockedMediaFolders": ["source-guid", "PrivateFolderName"],
    });
    rewrite_user_library_policy(
        &mut policy,
        &HashMap::from([("source-guid".into(), target)]),
    );
    assert_eq!(
        policy["EnabledFolders"],
        json!([target.simple().to_string()])
    );
    assert_eq!(
        policy["EnableContentDeletionFromFolders"],
        json!([target.simple().to_string()])
    );
    assert_eq!(
        policy["BlockedMediaFolders"],
        json!([target.simple().to_string(), "PrivateFolderName"])
    );
}

#[test]
fn conflicting_path_mappings_are_rejected() {
    let err = validate_path_mappings(vec![
        PathMapping {
            from: "/media/movies".into(),
            to: "/target/a".into(),
        },
        PathMapping {
            from: "/MEDIA/MOVIES/".into(),
            to: "/target/b".into(),
        },
    ])
    .unwrap_err();
    assert!(err.to_string().contains("Conflicting PathMappings"));
}

#[test]
fn user_library_preferences_are_rewritten_and_unknown_views_are_dropped() {
    let target = Uuid::new_v4();
    let mut configuration = json!({
        "OrderedViews": ["source-guid", "missing"],
        "LatestItemsExcludes": ["missing", "source-guid"],
        "MyMediaExcludes": [],
    });
    rewrite_user_library_configuration(
        &mut configuration,
        &HashMap::from([("source-guid".into(), target)]),
    );
    let mapped = json!([target.simple().to_string()]);
    assert_eq!(configuration["OrderedViews"], mapped);
    assert_eq!(configuration["LatestItemsExcludes"], mapped);
    assert_eq!(configuration["MyMediaExcludes"], json!([]));
}

#[test]
fn image_descriptors_include_each_backdrop_once() {
    assert_eq!(
        image_descriptors(&json!({
            "ImageTags": { "Primary": "a", "Backdrop": "b" },
            "BackdropImageTags": ["b", "c"],
            "Chapters": [
                { "ImageTag": "chapter-a" },
                { "ImageTag": null },
                { "ImageTag": "chapter-c" }
            ],
        })),
        vec![
            ("Backdrop".into(), 0),
            ("Backdrop".into(), 1),
            ("Chapter".into(), 0),
            ("Chapter".into(), 2),
            ("Primary".into(), 0),
        ]
    );
}

#[test]
fn media_stream_paths_follow_the_same_mapping_as_media_files() {
    let mut streams = json!([
        { "Type": "Subtitle", "Path": "D:\\Media\\Movie\\Movie.zh.srt" },
        { "Type": "Audio" }
    ]);
    let mappings = validate_path_mappings(vec![PathMapping {
        from: "D:\\Media".into(),
        to: "/media".into(),
    }])
    .unwrap();
    remap_media_stream_paths(&mut streams, &mappings);
    assert_eq!(streams[0]["Path"], "/media/Movie/Movie.zh.srt");
    assert!(streams[1].get("Path").is_none());
}

async fn spawn_mock_source(router: axum::Router) -> SourceEmby {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    SourceEmby::new(&format!("http://{addr}"), "test-key").unwrap()
}

#[tokio::test]
async fn paginator_rejects_early_empty_page_when_total_not_reached() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if start == 0 {
                Json(json!({
                    "Items": [{ "Id": "a" }, { "Id": "b" }],
                    "TotalRecordCount": 5
                }))
            } else {
                Json(json!({
                    "Items": [],
                    "TotalRecordCount": 5
                }))
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let err = source
        .fetch_paginated_items("early empty test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .expect_err("early empty page before TotalRecordCount must fail");
    assert!(
        err.to_string().contains("TotalRecordCount") || err.to_string().contains("truncated"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn paginator_continues_when_total_omitted_and_page_smaller_than_limit() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            match start {
                0 => Json(json!({ "Items": [{ "Id": "a" }, { "Id": "b" }] })),
                2 => Json(json!({ "Items": [{ "Id": "c" }, { "Id": "d" }] })),
                _ => Json(json!({ "Items": [] })),
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let items = source
        .fetch_paginated_items("missing total test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .unwrap();
    assert_eq!(items.len(), 4);
}

#[tokio::test]
async fn paginator_rejects_non_adjacent_cycle() {
    use axum::{Json, extract::Query, routing::get};
    let router = axum::Router::new().route(
        "/Items",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let start: usize = q
                .get("StartIndex")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            if start.is_multiple_of(2) {
                Json(json!({ "Items": [{ "Id": "a" }], "TotalRecordCount": 100 }))
            } else {
                Json(json!({ "Items": [{ "Id": "b" }], "TotalRecordCount": 100 }))
            }
        }),
    );
    let source = spawn_mock_source(router).await;
    let err = source
        .fetch_paginated_items("non-adjacent cycle test", |start| {
            let mut url = source.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("StartIndex", &start.to_string());
            Ok(url)
        })
        .await
        .expect_err("non-adjacent repeated page must fail");
    assert!(
        err.to_string().contains("repeated") || err.to_string().contains("identical"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn item_page_rejects_missing_items_field() {
    use axum::{Json, routing::get};
    let router = axum::Router::new().route("/Items", get(|| async { Json(json!({})) }));
    let source = spawn_mock_source(router).await;
    assert!(
        source.item_page("parent-1", "Movie", 0).await.is_err(),
        "item_page must reject response missing Items array"
    );
}

#[tokio::test]
async fn playback_history_bisection_clips_each_subwindow_so_clamped_days_zero_never_duplicates() {
    use axum::{
        Json,
        body::Body,
        extract::Query,
        http::{Response, StatusCode},
        response::IntoResponse,
        routing::get,
    };

    // Mock server:
    // - `days >= 2` streams >32 MiB to trigger `JsonFetchError::TooLarge` bisection cleanly
    // - `days == 0` clamps to 1 day (like Linlang's own Playback Reporting API),
    //   returning BOTH `end_date - 1` AND `end_date`!
    let router = axum::Router::new().route(
        "/user_usage_stats/UserPlaylist",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let days: i64 = q.get("days").and_then(|v| v.parse().ok()).unwrap_or(0);
            let end_date = q.get("end_date").cloned().unwrap_or_default();
            if days >= 2 {
                // Stream 33 MiB so `get_json_bounded` hits `JsonFetchError::TooLarge`
                // and triggers window bisection cleanly over real HTTP.
                let chunk = bytes::Bytes::from(vec![b' '; 1024 * 1024]);
                let stream = futures_util::stream::iter(
                    (0..33).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
                );
                let mut resp = Response::new(Body::from_stream(stream));
                *resp.status_mut() = StatusCode::OK;
                return resp;
            }
            let end = chrono::NaiveDate::parse_from_str(&end_date, "%Y-%m-%d").unwrap();
            let clamped_days = days.max(1);
            let start = end - chrono::Duration::days(clamped_days);
            let mut rows = Vec::new();
            let mut d = start;
            while d <= end {
                rows.push(json!({
                    "date": d.format("%Y-%m-%d").to_string(),
                    "time": "20:00:00",
                    "user_id": "u1",
                    "item_id": "m1",
                    "item_name": "Movie One",
                    "item_type": "Movie",
                    "duration": 120
                }));
                d += chrono::Duration::days(1);
            }
            Json(json!(rows)).into_response()
        }),
    );

    let source = spawn_mock_source(router).await;
    let win_start = chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
    let win_end = chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    let rows = source
        .user_playback_history_window("u1", win_start, win_end)
        .await
        .unwrap();
    let dates: Vec<String> = rows.into_iter().map(|r| r.date).collect();
    assert_eq!(
        dates,
        vec![
            "2026-12-20".to_string(),
            "2026-12-21".to_string(),
            "2026-12-22".to_string(),
        ],
        "bisected sub-window must clip rows to its own [start, end] so clamped days=0 never duplicates Dec 21"
    );
}

#[test]
fn rewrite_user_library_policy_and_configuration_normalize_guid_case_and_hyphens() {
    let movies_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    let tv_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let mut mappings = HashMap::new();
    // Simulate VirtualFolders storing hyphenated uppercase GUIDs while Emby
    // UserPolicy/UserConfiguration store 32-char compact lowercase GUIDs (and vice versa).
    mappings.insert("A1B2C3D4-E5F6-4708-9012-34567890ABCD".to_owned(), movies_id);
    mappings.insert("b2c3d4e5f6a74819a1234567890abcde".to_owned(), tv_id);

    let mut policy = json!({
        "EnableAllFolders": false,
        "EnabledFolders": ["a1b2c3d4e5f64708901234567890abcd"],
        "EnableContentDeletionFromFolders": ["a1b2c3d4-e5f6-4708-9012-34567890abcd"],
        "BlockedMediaFolders": ["B2C3D4E5-F6A7-4819-A123-4567890ABCDE", "KeepLiteralName"]
    });
    rewrite_user_library_policy(&mut policy, &mappings);

    assert_eq!(
        policy["EnabledFolders"],
        json!([movies_id.simple().to_string()]),
        "EnabledFolders must match across GUID hyphenation and case differences"
    );
    assert_eq!(
        policy["EnableContentDeletionFromFolders"],
        json!([movies_id.simple().to_string()]),
        "EnableContentDeletionFromFolders must match across GUID case differences"
    );
    assert_eq!(
        policy["BlockedMediaFolders"],
        json!([tv_id.simple().to_string(), "KeepLiteralName"]),
        "BlockedMediaFolders must rewrite GUIDs regardless of format while preserving literal names"
    );

    let mut configuration = json!({
        "OrderedViews": ["a1b2c3d4e5f64708901234567890abcd", "B2C3D4E5-F6A7-4819-A123-4567890ABCDE"],
        "LatestItemsExcludes": ["B2C3D4E5-F6A7-4819-A123-4567890ABCDE"]
    });
    rewrite_user_library_configuration(&mut configuration, &mappings);
    assert_eq!(
        configuration["OrderedViews"],
        json!([movies_id.simple().to_string(), tv_id.simple().to_string()])
    );
    assert_eq!(
        configuration["LatestItemsExcludes"],
        json!([tv_id.simple().to_string()])
    );
}
