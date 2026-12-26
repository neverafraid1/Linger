use super::*;

#[test]
fn multipart_info_detects_cd_suffix() {
    let info = multipart_info("/media/Movie Name CD2.mkv").unwrap();
    assert_eq!(info.base_name, "Movie Name");
    assert_eq!(info.base_key, "moviename");
    assert_eq!(info.part_number, 2);
}

#[test]
fn multipart_info_detects_part_suffix() {
    let first = multipart_info("/media/Movie.Name.Part 01.mp4").unwrap();
    let second = multipart_info("/media/Movie Name - part2.mp4").unwrap();
    assert_eq!(first.base_key, second.base_key);
    assert_eq!(first.part_number, 1);
    assert_eq!(second.part_number, 2);
}

#[test]
fn empty_theme_media_result_matches_emby_empty_shape() {
    assert_eq!(
        empty_theme_media_result(42),
        json!({
            "ThemeVideosResult": { "OwnerId": 42, "Items": [], "TotalRecordCount": 0 },
            "ThemeSongsResult": { "OwnerId": 42, "Items": [], "TotalRecordCount": 0 },
            "SoundtrackSongsResult": { "OwnerId": 0, "Items": [], "TotalRecordCount": 0 },
        })
    );
}

#[test]
fn invalid_browse_user_id_matches_emby_plain_text_error() {
    let auth = AuthenticatedUser {
        user_id: Uuid::nil(),
        user_name: None,
        is_admin: true,
        is_api_key: true,
        device_id: String::new(),
        client_name: None,
        token: String::new(),
        session_id: String::new(),
    };
    match user_id_from_query(&auth, Some("not-an-id")).unwrap_err() {
        AppError::PlainText { status, message } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(message, "Unrecognized Guid format.");
        }
        error => panic!("expected plain-text Emby error, got {error:?}"),
    }
}

#[test]
fn stable_numeric_id_uses_nonzero_fallback_for_zero_guid() {
    assert_eq!(stable_numeric_id("00000000-0000-0000-0000-000000000000"), 1);
}

#[test]
fn recommendation_limits_preserve_emby_parse_failures() {
    assert_eq!(parse_recommendation_limit(None).unwrap(), None);
    assert_eq!(parse_recommendation_limit(Some("0")).unwrap(), Some(0));
    assert_eq!(parse_recommendation_limit(Some("-1")).unwrap(), Some(-1));
    let error = parse_recommendation_limit(Some("not-a-number")).unwrap_err();
    assert!(matches!(
        error,
        AppError::PlainText {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            ..
        }
    ));
    assert_eq!(
        error.to_string(),
        "The input string 'not-a-number' was not in a correct format."
    );
}

#[test]
fn recommendation_parent_validation_accepts_emby_resource_id_forms() {
    assert!(validate_recommendation_parent_id("42").is_ok());
    assert!(validate_recommendation_parent_id("0").is_ok());
    let error = validate_recommendation_parent_id("not-an-item").unwrap_err();
    assert_eq!(error.to_string(), "Unrecognized Guid format.");
}

#[test]
fn recommendation_category_id_prefers_numeric_person_id() {
    let numeric = RecommendationPerson {
        id: Some("1234".into()),
        name: "Example Actor".into(),
        kind: "Actor".into(),
    };
    let opaque = RecommendationPerson {
        id: Some("tmdb:1234".into()),
        name: "Example Actor".into(),
        kind: "Actor".into(),
    };
    assert_eq!(recommendation_category_id(&numeric), 1234);
    assert_eq!(
        recommendation_category_id(&opaque),
        stable_numeric_id("Example Actor")
    );
}

#[test]
fn show_resource_errors_preserve_emby_literals() {
    assert!(is_well_formed_media_id("42"));
    assert!(is_well_formed_media_id("0"));
    assert!(!is_well_formed_media_id("not-an-item"));

    match requested_show_item_not_found() {
        AppError::PlainText { status, message } => {
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(message, "找不到所请求的项目。可能已从服务器中删除了。");
        }
        other => panic!("expected plain-text Emby error, got {other:?}"),
    }
}

#[test]
fn episode_query_scope_accepts_yamby_season_path() {
    let series = 100_i64;
    let season = 101_i64;
    let season_target = ShowEpisodesTarget {
        series_id: series,
        season_id: Some(season),
        access_item_id: series,
        access_item_row: None,
    };
    assert_eq!(
        episode_query_scope(&season_target, Some(season), None),
        (None, Some(season), None)
    );
    assert_eq!(
        episode_query_scope(&season_target, None, None),
        (None, Some(season), None)
    );

    let series_target = ShowEpisodesTarget {
        series_id: series,
        season_id: None,
        access_item_id: series,
        access_item_row: None,
    };
    assert_eq!(
        episode_query_scope(&series_target, None, Some(4)),
        (Some(series), None, Some(4))
    );
}

#[test]
fn show_season_parser_matches_emby_empty_and_format_behavior() {
    assert_eq!(parse_show_season_number(None).unwrap(), None);
    assert_eq!(parse_show_season_number(Some("   ")).unwrap(), None);
    assert_eq!(parse_show_season_number(Some(" 2 ")).unwrap(), Some(2));

    let malformed = parse_show_season_number(Some("wat")).unwrap_err();
    assert_eq!(
        malformed.to_string(),
        "The input string 'wat' was not in a correct format."
    );
    let overflow = parse_show_season_number(Some("2147483648")).unwrap_err();
    assert_eq!(
        overflow.to_string(),
        "Value was either too large or too small for an Int32."
    );
}

#[test]
fn show_browse_total_can_be_suppressed_without_hiding_items() {
    assert_eq!(browse_total_record_count(&BrowseQuery::default(), 7), 7);
    assert_eq!(
        browse_total_record_count(
            &BrowseQuery {
                enable_total_record_count: Some(false),
                ..Default::default()
            },
            7,
        ),
        0
    );
}

#[test]
fn show_browse_filters_follow_emby_item_filter_precedence() {
    let query = BrowseQuery {
        filters: Some("IsUnplayed,IsFavorite".into()),
        ..Default::default()
    };
    assert_eq!(browse_requested_is_played(&query), Some(false));
    assert_eq!(browse_requested_is_favorite(&query), Some(true));

    let direct_value_wins = BrowseQuery {
        is_played: Some(false),
        filters: Some("IsPlayed".into()),
        ..Default::default()
    };
    assert_eq!(browse_requested_is_played(&direct_value_wins), Some(false));
}

#[test]
fn show_browse_sort_options_keep_emby_episode_defaults() {
    assert_eq!(
        show_sort_options(&BrowseQuery {
            sort_order: Some("Descending".into()),
            ..Default::default()
        }),
        ("ParentIndexNumber".into(), "Ascending".into())
    );
    assert_eq!(
        show_sort_options(&BrowseQuery {
            sort_by: Some("IndexNumber".into()),
            sort_order: Some("Descending".into()),
            ..Default::default()
        }),
        ("IndexNumber".into(), "Descending".into())
    );
    assert_eq!(
        show_sort_options(&BrowseQuery {
            sort_by: Some("ParentIndexNumber,IndexNumber".into()),
            sort_order: Some("Descending".into()),
            ..Default::default()
        }),
        ("ParentIndexNumber".into(), "Descending".into())
    );
    assert_eq!(
        show_sort_options(&BrowseQuery {
            sort_by: Some("SortName".into()),
            sort_order: Some("Descending".into()),
            ..Default::default()
        }),
        ("ParentIndexNumber".into(), "Ascending".into())
    );
}

#[test]
fn library_folder_ancestors_match_emby_movie_and_series_paths() {
    let mut library = emby_db::models::LibraryRow {
        id: 10,
        name: "动画电影".into(),
        r#type: "movies".into(),
        paths: json!(["/CloudNAS/Movies/动画电影"]),
        options: json!({}),
        created_at: chrono::Utc::now(),
        last_scan_at: None,
    };

    let mut ancestors = Vec::new();
    append_library_folder_ancestors(
        &mut ancestors,
        Some("/CloudNAS/Movies/动画电影/1/101忠狗 (1961)/movie.mkv"),
        false,
        &library,
        "srv",
    );
    assert_eq!(ancestors.len(), 4);
    assert_eq!(ancestors[0]["Type"], "Folder");
    assert_eq!(ancestors[0]["Name"], "101忠狗 (1961)");
    assert_eq!(
        ancestors[0]["Path"],
        "/CloudNAS/Movies/动画电影/1/101忠狗 (1961)"
    );
    assert_eq!(ancestors[1]["Type"], "Folder");
    assert_eq!(ancestors[1]["Name"], "1");
    assert_eq!(ancestors[1]["Path"], "/CloudNAS/Movies/动画电影/1");
    assert_eq!(ancestors[2]["Type"], "Folder");
    assert_eq!(ancestors[2]["Id"], "10");
    assert_eq!(ancestors[2]["Path"], "/CloudNAS/Movies/动画电影");
    assert_eq!(ancestors[3]["Type"], "AggregateFolder");

    // Flat series under library root exposes a single Folder ancestor (library root).
    library.name = "动漫".into();
    library.paths = json!(["/CloudNAS/TV/动漫"]);
    let mut flat_series = Vec::new();
    append_library_folder_ancestors(
        &mut flat_series,
        Some("/CloudNAS/TV/动漫/进击的巨人 (2013)"),
        true,
        &library,
        "srv",
    );
    let folders: Vec<&Value> = flat_series
        .iter()
        .filter(|v| v["Type"] == "Folder")
        .collect();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["Path"], "/CloudNAS/TV/动漫");

    // Nested series under letter subfolder exposes that subfolder as the single Folder ancestor.
    let mut nested_series = Vec::new();
    append_library_folder_ancestors(
        &mut nested_series,
        Some("/CloudNAS/TV/动漫/0/0.5的男人 (2023)"),
        true,
        &library,
        "srv",
    );
    let folders: Vec<&Value> = nested_series
        .iter()
        .filter(|v| v["Type"] == "Folder")
        .collect();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["Path"], "/CloudNAS/TV/动漫/0");
    assert_eq!(nested_series[1]["Type"], "CollectionFolder");
    assert_eq!(nested_series[2]["Type"], "AggregateFolder");

    // Pathless anchor leaves ancestors untouched.
    let mut empty = Vec::new();
    append_library_folder_ancestors(&mut empty, None, true, &library, "srv");
    assert!(empty.is_empty());
}

#[test]
fn episode_lite_projection_guard_blocks_omitted_jsonb_fields() {
    let default_q = BrowseQuery {
        fields: Some("Overview,PrimaryImageAspectRatio,ProviderIds,Path".into()),
        ..Default::default()
    };
    assert!(
        default_q
            .list_options(ItemProjection::ShowBrowse, false)
            .can_use_episode_lite_projection()
    );
    assert!(
        BrowseQuery::default()
            .list_options(ItemProjection::ShowBrowse, false)
            .can_use_episode_lite_projection()
    );

    for heavy_fields in [
        "People",
        "MediaSources",
        "MediaStreams",
        "Chapters",
        "ExternalUrls",
        "RemoteTrailers",
        "Genres",
        "GenreItems",
        "Studios",
        "Tags",
        "TagItems",
        "LockedFields",
        "Bitrate",
        "RealFrameRate",
        "Overview,People",
    ] {
        let q = BrowseQuery {
            fields: Some(heavy_fields.into()),
            ..Default::default()
        };
        assert!(
            !q.list_options(ItemProjection::ShowBrowse, false)
                .can_use_episode_lite_projection(),
            "expected lite projection disabled for Fields={heavy_fields}"
        );
    }
}

#[test]
fn show_episodes_cache_key_skips_high_cardinality_filters_and_tracks_all_params() {
    let user_a = Uuid::from_u128(1);
    let user_b = Uuid::from_u128(2);
    let base_access = UserAccessContext {
        is_admin: false,
        can_download: true,
        visible_library_ids: vec![10, 20],
        parental_rating_limit: None,
        tag_visibility_policy: None,
    };
    let base_query = BrowseQuery {
        fields: Some("Overview,PrimaryImageAspectRatio".into()),
        ..Default::default()
    };
    let base_key = show_episodes_cache_key(user_a, 67257, &base_query, false, &base_access)
        .expect("standard browse query should be cacheable");

    // Uncached high-cardinality / rare filter parameters return None.
    type BrowseMutation = fn(&mut BrowseQuery);
    let uncached_cases: &[(&str, BrowseMutation)] = &[
        ("search_term", |q| q.search_term = Some("ep".into())),
        ("parent_id", |q| q.parent_id = Some("10".into())),
        ("ids", |q| q.ids = Some("100,101".into())),
        ("exclude_item_ids", |q| {
            q.exclude_item_ids = Some("100".into())
        }),
        ("filters", |q| q.filters = Some("IsPlayed".into())),
        ("is_played", |q| q.is_played = Some(true)),
        ("is_favorite", |q| q.is_favorite = Some(true)),
        ("has_overview", |q| q.has_overview = Some(true)),
        ("has_subtitles", |q| q.has_subtitles = Some(true)),
        ("is_special_season", |q| q.is_special_season = Some(false)),
    ];
    for &(label, mutate) in uncached_cases {
        let mut q = BrowseQuery {
            fields: base_query.fields.clone(),
            ..Default::default()
        };
        mutate(&mut q);
        assert!(
            show_episodes_cache_key(user_a, 67257, &q, false, &base_access).is_none(),
            "expected cache bypass for {label}"
        );
    }

    // Changing any output-affecting parameter produces a distinct cache key.
    assert_ne!(
        show_episodes_cache_key(user_b, 67257, &base_query, false, &base_access).unwrap(),
        base_key
    );
    assert_ne!(
        show_episodes_cache_key(user_a, 67258, &base_query, false, &base_access).unwrap(),
        base_key
    );
    assert_ne!(
        show_episodes_cache_key(user_a, 67257, &base_query, true, &base_access).unwrap(),
        base_key
    );
    let mut rated_access = base_access.clone();
    rated_access.parental_rating_limit = Some(8);
    assert_ne!(
        show_episodes_cache_key(user_a, 67257, &base_query, false, &rated_access).unwrap(),
        base_key
    );
    let mut no_download_access = base_access.clone();
    no_download_access.can_download = false;
    assert_ne!(
        show_episodes_cache_key(user_a, 67257, &base_query, false, &no_download_access).unwrap(),
        base_key
    );

    let variants: &[(&str, BrowseMutation)] = &[
        ("season_id", |q| q.season_id = Some("99".into())),
        ("season", |q| q.season = Some("2".into())),
        ("sort_by", |q| q.sort_by = Some("DateCreated".into())),
        ("start_index", |q| q.start_index = Some(10)),
        ("limit", |q| q.limit = Some(20)),
        ("fields", |q| q.fields = Some("People".into())),
        ("enable_images", |q| q.enable_images = Some(false)),
        ("enable_image_types_empty", |q| {
            q.enable_image_types = Some(String::new());
        }),
        ("enable_image_types_primary", |q| {
            q.enable_image_types = Some("Primary".into());
        }),
        ("image_type_limit", |q| q.image_type_limit = Some(1)),
        ("enable_user_data", |q| q.enable_user_data = Some(false)),
        ("enable_total_record_count", |q| {
            q.enable_total_record_count = Some(false);
        }),
        ("start_item_id", |q| q.start_item_id = Some("555".into())),
        ("adjacent_to", |q| q.adjacent_to = Some("555".into())),
    ];
    for &(label, mutate) in variants {
        let mut q = BrowseQuery {
            fields: base_query.fields.clone(),
            ..Default::default()
        };
        mutate(&mut q);
        let variant_key = show_episodes_cache_key(user_a, 67257, &q, false, &base_access).unwrap();
        assert_ne!(
            variant_key, base_key,
            "cache key must vary when {label} changes"
        );
    }
}
