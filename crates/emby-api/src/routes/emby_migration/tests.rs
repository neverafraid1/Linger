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
