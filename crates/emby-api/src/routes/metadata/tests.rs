use super::*;

#[test]
fn person_remote_search_omits_movie_only_fields() {
    let result = MetadataSearchResult {
        name: "Example Person".into(),
        provider_name: "TheMovieDb".into(),
        external_id: "42".into(),
        original_name: None,
        alternate_names: Vec::new(),
        image_url: Some("https://images.example/person.jpg".into()),
        year: Some(1980),
        premiere_date: Some("1980-01-01".into()),
        overview: None,
        provider_ids: std::collections::HashMap::from([("Tmdb".into(), "42".into())]),
    };

    let item = remote_search_result_json(result, "Person");

    assert_eq!(item["Name"], "Example Person");
    assert_eq!(item["SearchProviderName"], "TheMovieDb");
    assert_eq!(item["ProviderIds"]["Tmdb"], "42");
    assert!(item.get("ProductionYear").is_none());
    assert!(item.get("PremiereDate").is_none());
}

#[test]
fn image_replacement_respects_explicit_refresh_parameters() {
    for (params, expected) in [
        ("ReplaceAllMetadata=true&ReplaceAllImages=false", false),
        ("ReplaceAllMetadata=true&ImageRefreshMode=None", false),
        ("ReplaceAllMetadata=true", true),
        (
            "MetadataRefreshMode=FullRefresh&ReplaceAllImages=false",
            false,
        ),
        (
            "MetadataRefreshMode=FullRefresh&ImageRefreshMode=FullRefresh",
            true,
        ),
    ] {
        let query: RefreshQuery = serde_urlencoded::from_str(params).unwrap();
        assert_eq!(query.replacement_flags(), (true, expected), "{params}");
    }
}

#[test]
fn series_refresh_defaults_to_recursive_without_overriding_explicit_choice() {
    assert!(refresh_is_recursive(None, "Series"));
    assert!(!refresh_is_recursive(None, "Season"));
    assert!(!refresh_is_recursive(None, "Episode"));
    assert!(!refresh_is_recursive(Some(false), "Series"));
    assert!(refresh_is_recursive(Some(true), "Episode"));
}

#[test]
fn box_set_remote_search_matches_emby_result_shape() {
    let result = MetadataSearchResult {
        name: "Example Collection".into(),
        provider_name: "TheMovieDb".into(),
        external_id: "1241".into(),
        original_name: None,
        alternate_names: Vec::new(),
        image_url: Some("https://images.example/collection.jpg".into()),
        year: None,
        premiere_date: None,
        overview: Some("Example overview".into()),
        provider_ids: std::collections::HashMap::from([("Tmdb".into(), "1241".into())]),
    };

    let item = remote_search_result_json(result, "BoxSet");

    assert_eq!(
        item.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec![
            "Artists",
            "ImageUrl",
            "Name",
            "ProviderIds",
            "SearchProviderName"
        ]
    );
    assert_eq!(item["ProviderIds"]["Tmdb"], "1241");
}

#[test]
fn manual_identification_requires_usable_direct_provider_ids() {
    for ids in [
        Value::Null,
        json!([]),
        json!({}),
        json!({ "Tmdb": "" }),
        json!({ "Tmdb": "   " }),
        json!({ "Tmdb": "abc" }),
        json!({ "Tmdb": "-1" }),
        json!({ "Tmdb": "0" }),
        json!({ "Tmdb": "12:abc" }),
        json!({ "Tmdb": "42:1:2" }),
        json!({ "Tvdb": "42:1" }),
        json!({ "Tvdb": "１２" }),
        json!({ "Tvdb": "+12" }),
        json!({ "TmdbCollection": "000" }),
        json!({ "Tmdb": "123", "TmdbCollection": "abc" }),
        json!({ "Tmdb": "123", "Tvdb": "-2" }),
        json!({ "Tmdb": "123", "TmdbSeries": "abc" }),
        json!({ "Imdb": "nm123" }),
        json!({ "Imdb": "tt" }),
        json!({ "Imdb": "tt12x" }),
        json!({ "Imdb": "tt１２" }),
        json!({ "Unsupported": "123" }),
        json!({ "TmdbSeries": "123" }),
        json!({ "Tmdb": 123 }),
        json!({ "Tmdb": "123", "Tvdb": null }),
        json!({ "Tmdb": "123", "Imdb": " " }),
        json!({ "Tmdb": "123", " tmdb ": "456" }),
    ] {
        assert!(
            matches!(
                normalize_manual_identification_provider_ids(&ids),
                Err(AppError::ValidationError(_))
            ),
            "{ids}"
        );
    }
}

#[test]
fn manual_identification_normalizes_only_trusted_direct_ids() {
    let ids = normalize_manual_identification_provider_ids(&json!({
        " TMDB ": " 79277 ",
        "tvdb": "273361",
        "IMDB": " TT01368471 ",
        "Unsupported": "123"
    }))
    .unwrap();
    assert_eq!(
        json!(ids),
        json!({ "Tmdb": "79277", "Tvdb": "273361", "Imdb": "tt01368471" })
    );
}

#[test]
fn collection_id_only_authorizes_a_collection_lookup() {
    let ids = normalize_manual_identification_provider_ids(&json!({
        "tmdbcollection": " 0042 "
    }))
    .unwrap();
    assert!(manual_ids_for_target(ids.clone(), false).is_err());
    assert_eq!(
        json!(manual_ids_for_target(ids, true).unwrap()),
        json!({"Tmdb": "42"})
    );
    let conflicting = normalize_manual_identification_provider_ids(&json!({
        "TmdbCollection": "42", "Tmdb": "43"
    }))
    .unwrap();
    assert!(manual_ids_for_target(conflicting, true).is_err());
}

#[test]
fn series_search_result_requires_complete_child_numbering() {
    let ids = normalize_manual_identification_provider_ids(&json!({ "Tmdb": "42" })).unwrap();
    for (kind, season, index) in [
        ("Season", None, None),
        ("Season", None, Some(-1)),
        ("Episode", Some(-1), Some(2)),
        ("Episode", Some(1), Some(0)),
        ("Episode", None, None),
        ("Episode", Some(1), None),
        ("Episode", None, Some(2)),
    ] {
        assert!(matches!(
            series_search_ids_for_child_fields(kind, season, index, &ids),
            Err(AppError::ValidationError(_))
        ));
    }
    assert_eq!(
        series_search_ids_for_child_fields("Episode", Some(0), Some(1), &ids).unwrap(),
        json!({ "Tmdb": "42:0:1", "TmdbSeries": "42" })
    );
}

#[test]
fn series_search_result_requires_a_provider_that_can_identify_children() {
    let ids = normalize_manual_identification_provider_ids(&json!({ "Imdb": "tt42" })).unwrap();
    assert!(matches!(
        series_search_ids_for_child_fields("Season", None, Some(1), &ids),
        Err(AppError::ValidationError(_))
    ));
    assert_eq!(
        series_search_ids_for_child_fields("Series", None, None, &ids).unwrap(),
        json!({ "Imdb": "tt42" })
    );
}

#[test]
fn series_search_result_is_scoped_to_the_selected_episode() {
    let ids = normalize_manual_identification_provider_ids(&json!({
        "Tmdb": "79277",
        "Tvdb": "273361",
        "Imdb": "tt1368471"
    }))
    .unwrap();

    assert_eq!(
        series_search_ids_for_child_fields("Episode", Some(1), Some(1), &ids).unwrap(),
        json!({
            "Tmdb": "79277:1:1",
            "TmdbSeries": "79277",
            "Tvdb": "273361:1:1"
        })
    );
}

#[test]
fn series_search_result_is_scoped_to_the_selected_season() {
    let ids = normalize_manual_identification_provider_ids(&json!({
        "Tmdb": "79277",
        "Tvdb": "273361"
    }))
    .unwrap();
    assert_eq!(
        series_search_ids_for_child_fields("Season", None, Some(2), &ids).unwrap(),
        json!({
            "Tmdb": "79277:2",
            "TmdbSeries": "79277",
            "Tvdb": "273361:2"
        })
    );
}

#[test]
fn remote_image_provider_order_uses_library_priority_and_public_names() {
    let configured = vec![
        "FanArt".into(),
        "TheMovieDb".into(),
        "TheTVDB".into(),
        "Image Capture".into(),
    ];
    let names: Vec<_> = remote_image_provider_order(&configured, false)
        .into_iter()
        .map(RemoteImageProvider::name)
        .collect();
    assert_eq!(names, ["FanArt", "TheMovieDb", "TheTVDB"]);
}

#[test]
fn remote_image_provider_order_defaults_to_emby_provider_order() {
    let names: Vec<_> = remote_image_provider_order(&[], true)
        .into_iter()
        .map(RemoteImageProvider::name)
        .collect();
    assert_eq!(names, ["FanArt", "TheMovieDb", "TheTVDB"]);
}

#[test]
fn explicit_empty_remote_image_fetchers_do_not_fall_back_to_defaults() {
    assert!(remote_image_provider_order(&[], false).is_empty());
}

#[test]
fn remote_image_provider_descriptors_match_emby_capabilities() {
    let providers = [
        RemoteImageProvider::FanArt,
        RemoteImageProvider::TheMovieDb,
        RemoteImageProvider::TheTvDb,
    ];
    assert_eq!(
        remote_image_provider_descriptors(&providers, "Movie"),
        vec![
            json!({
                "Name": "FanArt",
                "SupportedImages": ["Primary", "Thumb", "Art", "Logo", "Disc", "Banner", "Backdrop"],
            }),
            json!({
                "Name": "TheMovieDb",
                "SupportedImages": ["Primary", "Backdrop", "Logo"],
            }),
            json!({
                "Name": "TheTVDB",
                "SupportedImages": ["Primary", "Banner", "Backdrop", "Logo", "Art"],
            }),
        ]
    );

    assert_eq!(
        remote_image_provider_descriptors(&providers, "Episode"),
        vec![
            json!({
                "Name": "TheMovieDb",
                "SupportedImages": ["Primary"],
            }),
            json!({
                "Name": "TheTVDB",
                "SupportedImages": ["Primary"],
            }),
        ]
    );
}

#[test]
fn remote_image_info_omits_absent_fields_and_reports_the_provider_rating_type() {
    let tmdb = emby_metadata::provider::RemoteImageResult {
        url: "https://images.example/primary.jpg".into(),
        thumbnail_url: None,
        image_type: "Primary".into(),
        width: None,
        height: None,
        language: None,
        provider_name: "TheMovieDb".into(),
        rating: None,
        vote_count: None,
    };
    let fanart = emby_metadata::provider::RemoteImageResult {
        provider_name: "FanArt".into(),
        ..tmdb.clone()
    };

    let tmdb_json = remote_image_info_json(&tmdb);
    assert_eq!(tmdb_json["RatingType"], "Score");
    assert!(tmdb_json.get("Language").is_none());
    assert!(tmdb_json.get("ThumbnailUrl").is_none());
    assert_eq!(remote_image_info_json(&fanart)["RatingType"], "Likes");
}

#[test]
fn metadata_writer_errors_keep_reference_emby_text_and_statuses() {
    assert!(matches!(parse_metadata_read_resource_id("0"), Ok(None)));
    match parse_metadata_read_resource_id("malformed") {
        Err(AppError::PlainText { status, message }) => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(message, "Unrecognized Guid format.");
        }
        other => panic!("expected plain-text GUID error, got {other:?}"),
    }
    match parse_metadata_apply_resource_id("0") {
        Err(AppError::PlainText { status, message }) => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                message,
                "Object reference not set to an instance of an object."
            );
        }
        other => panic!("expected plain-text missing-item error, got {other:?}"),
    }
    match parse_metadata_download_resource_id("0") {
        Err(AppError::PlainText { status, message }) => {
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(message, "找不到所请求的项目。可能已从服务器中删除了。");
        }
        other => panic!("expected plain-text requested-item error, got {other:?}"),
    }
}

#[test]
fn empty_local_metadata_order_keeps_emby_nfo_default_enabled() {
    let defaults = json!({ "DisabledLocalMetadataReaders": [] });
    assert!(scrape_options_from_library_options(&defaults, "Movie").read_local_metadata);

    let explicitly_disabled = json!({
        "DisabledLocalMetadataReaders": ["Nfo"],
        "LocalMetadataReaderOrder": []
    });
    assert!(
        !scrape_options_from_library_options(&explicitly_disabled, "Movie").read_local_metadata
    );

    let different_reader_only = json!({ "LocalMetadataReaderOrder": ["Other"] });
    assert!(
        !scrape_options_from_library_options(&different_reader_only, "Movie").read_local_metadata
    );
}

#[test]
fn explicit_empty_fetchers_remain_disabled_for_manual_metadata_actions() {
    let options = json!({
        "TypeOptions": [{
            "Type": "Movie",
            "MetadataFetchers": [],
            "MetadataFetcherOrder": [],
            "ImageFetchers": [],
            "ImageFetcherOrder": []
        }]
    });
    let scrape_options = scrape_options_from_library_options(&options, "Movie");

    assert!(scrape_options.metadata_fetchers_configured);
    assert!(scrape_options.metadata_fetcher_order.is_empty());
    assert!(scrape_options.image_fetchers_configured);
    assert!(scrape_options.image_fetcher_order.is_empty());
    assert!(
        remote_image_provider_order(
            &scrape_options.image_fetcher_order,
            !scrape_options.image_fetchers_configured,
        )
        .is_empty()
    );
}

#[test]
fn configured_source_priority_follows_library_metadata_order() {
    let configured = vec!["TheTVDB".into(), "TheMovieDb".into()];
    assert_eq!(configured_source_priority("TheTvDb", &configured, 3), 2);
    assert_eq!(configured_source_priority("TheMovieDb", &configured, 2), 3);
    assert_eq!(configured_source_priority("FanArt", &configured, 4), 4);
}

#[test]
fn series_external_ids_only_expose_episode_groups_with_a_tmdb_id() {
    let without_tmdb = std::collections::HashMap::new();
    let no_group = external_id_infos_for_item("Series", &without_tmdb);
    assert!(no_group.iter().all(|info| info["Key"] != "TmdbEg"));

    let with_tmdb = std::collections::HashMap::from([("Tmdb".into(), "301175".into())]);
    let group = external_id_infos_for_item("Series", &with_tmdb)
        .into_iter()
        .find(|info| info["Key"] == "TmdbEg")
        .expect("series with a TMDB ID should expose the episode group provider");
    assert_eq!(
        group["UrlFormatString"],
        "https://www.themoviedb.org/tv/301175/episode_group/{0}"
    );
}

#[test]
fn parental_rating_options_match_emby_order_and_values() {
    assert_eq!(
        parental_rating_options(),
        json!([
            { "Name": "TV-Y", "Value": 1 },
            { "Name": "APPROVED", "Value": 1 },
            { "Name": "G", "Value": 1 },
            { "Name": "E", "Value": 1 },
            { "Name": "EC", "Value": 1 },
            { "Name": "TV-G", "Value": 1 },
            { "Name": "TV-Y7", "Value": 3 },
            { "Name": "TV-Y7-FV", "Value": 4 },
            { "Name": "PG", "Value": 5 },
            { "Name": "TV-PG", "Value": 5 },
            { "Name": "PG-13", "Value": 7 },
            { "Name": "T", "Value": 7 },
            { "Name": "TV-14", "Value": 8 },
            { "Name": "R", "Value": 9 },
            { "Name": "M", "Value": 9 },
            { "Name": "TV-MA", "Value": 9 },
            { "Name": "NC-17", "Value": 10 },
            { "Name": "AO", "Value": 15 },
            { "Name": "RP", "Value": 15 },
            { "Name": "UR", "Value": 15 },
            { "Name": "X", "Value": 15 },
            { "Name": "XXX", "Value": 15 },
        ])
    );
}

#[test]
fn remote_image_provider_ids_resolve_hierarchy_and_movie_tvdb_correctly() {
    use emby_metadata::provider::MediaType;
    use std::collections::HashMap;

    let empty = HashMap::new();
    let movie_ids = HashMap::from([
        ("Tmdb".to_string(), "27205".to_string()),
        ("Tvdb".to_string(), "444".to_string()),
    ]);
    let movie = resolve_remote_image_provider_ids(MediaType::Movie, &movie_ids, &empty, None, None);
    assert_eq!(movie.tmdb_id.as_deref(), Some("27205"));
    assert_eq!(movie.tvdb_id.as_deref(), Some("444"));
    assert_eq!(movie.fanart_id.as_deref(), Some("27205"));

    let series_ids = HashMap::from([
        ("Tmdb".to_string(), "1396".to_string()),
        ("Tvdb".to_string(), "81189".to_string()),
    ]);
    // Season without TmdbSeries/Tvdb on itself must inherit from parent Series
    // with proper `:season` hierarchy keys for TMDB, TVDB, and FanArt.
    let season =
        resolve_remote_image_provider_ids(MediaType::Season, &empty, &series_ids, None, Some(2));
    assert_eq!(season.tmdb_id.as_deref(), Some("1396:2"));
    assert_eq!(season.tvdb_id.as_deref(), Some("81189:2"));
    assert_eq!(season.fanart_id.as_deref(), Some("81189:2"));

    // Episode must format `series:season:episode` for TMDB/TVDB and use the
    // parent Series TVDB ID for FanArt (never the episode's own TVDB ID).
    let episode_ids = HashMap::from([("Tvdb".to_string(), "349232".to_string())]);
    let episode = resolve_remote_image_provider_ids(
        MediaType::Episode,
        &episode_ids,
        &series_ids,
        Some(1),
        Some(5),
    );
    assert_eq!(episode.tmdb_id.as_deref(), Some("1396:1:5"));
    assert_eq!(episode.tvdb_id.as_deref(), Some("349232"));
    assert_eq!(episode.fanart_id.as_deref(), Some("81189"));

    let episode_no_own_tvdb = resolve_remote_image_provider_ids(
        MediaType::Episode,
        &empty,
        &series_ids,
        Some(1),
        Some(5),
    );
    assert_eq!(episode_no_own_tvdb.tvdb_id.as_deref(), Some("81189:1:5"));
}

#[test]
fn combine_metadata_search_errors_preserves_single_error_and_avoids_500() {
    let single_auth = combine_metadata_search_errors(vec![(
        "TheMovieDb",
        AppError::ValidationError("TMDB 认证失败（HTTP 401），请检查 API Key 配置".into()),
    )]);
    assert!(matches!(single_auth, AppError::ValidationError(_)));

    let multi = combine_metadata_search_errors(vec![
        (
            "TheMovieDb",
            AppError::GatewayTimeout("请求 TMDB 超时".into()),
        ),
        ("TheTvDb", AppError::BadGateway("TVDB 返回异常状态".into())),
    ]);
    assert!(matches!(multi, AppError::BadGateway(_)));
    let msg = multi.to_string();
    assert!(msg.contains("TheMovieDb") && msg.contains("TheTvDb"));
}

#[test]
fn fetcher_matches_handles_bangumi_aliases() {
    for alias in [
        "Bangumi", "bangumi", "BANGUMI", "bgm", "BGM", "bgm.tv", "BGM.TV",
    ] {
        assert!(fetcher_matches(alias, "Bangumi"), "alias = {alias}");
    }
    assert!(!fetcher_matches("TheMovieDb", "Bangumi"));
    assert!(!fetcher_matches("Bangumi", "TheMovieDb"));
}

#[test]
fn remote_image_provider_order_excludes_bangumi_by_default_and_preserves_explicit_order() {
    let default_order = remote_image_provider_order(&[], true);
    assert!(!default_order.contains(&RemoteImageProvider::Bangumi));

    let configured = vec!["Bangumi".into(), "TheMovieDb".into()];
    let ordered = remote_image_provider_order(&configured, false);
    assert_eq!(
        ordered,
        vec![
            RemoteImageProvider::Bangumi,
            RemoteImageProvider::TheMovieDb
        ]
    );
    let names: Vec<_> = ordered.into_iter().map(RemoteImageProvider::name).collect();
    assert_eq!(names, ["Bangumi", "TheMovieDb"]);

    let aliased = vec!["bgm.tv".into(), "Bangumi".into(), "TheMovieDb".into()];
    assert_eq!(
        remote_image_provider_order(&aliased, false),
        vec![
            RemoteImageProvider::Bangumi,
            RemoteImageProvider::TheMovieDb
        ]
    );
}

#[test]
fn external_id_infos_include_bangumi_for_supported_media_types() {
    let empty = std::collections::HashMap::new();
    for (item_type, expected_url) in [
        ("Movie", "https://bgm.tv/subject/{0}"),
        ("Series", "https://bgm.tv/subject/{0}"),
        ("Season", "https://bgm.tv/subject/{0}"),
        ("Episode", "https://bgm.tv/ep/{0}"),
    ] {
        let infos = external_id_infos_for_item(item_type, &empty);
        let bangumi = infos
            .iter()
            .find(|info| info["Key"] == "Bangumi")
            .unwrap_or_else(|| panic!("{item_type} should expose Bangumi external ID info"));
        assert_eq!(bangumi["Name"], "Bangumi");
        assert_eq!(bangumi["Website"], "https://bgm.tv");
        assert_eq!(bangumi["UrlFormatString"], expected_url);
        assert_eq!(bangumi["IsSupportedAsIdentifier"], true);
    }

    for item_type in ["Person", "BoxSet"] {
        let infos = external_id_infos_for_item(item_type, &empty);
        assert!(
            infos.iter().all(|info| info["Key"] != "Bangumi"),
            "{item_type} should not expose Bangumi external ID info"
        );
    }
}

#[test]
fn bangumi_remote_image_provider_ids_and_descriptors() {
    use emby_metadata::provider::MediaType;
    use std::collections::HashMap;

    let empty = HashMap::new();
    let movie_ids = HashMap::from([("Bangumi".to_string(), "400602".to_string())]);
    let movie = resolve_remote_image_provider_ids(MediaType::Movie, &movie_ids, &empty, None, None);
    assert_eq!(movie.bangumi_id.as_deref(), Some("400602"));

    let series_ids = HashMap::from([("Bangumi".to_string(), "389772".to_string())]);
    let series =
        resolve_remote_image_provider_ids(MediaType::Series, &series_ids, &empty, None, None);
    assert_eq!(series.bangumi_id.as_deref(), Some("389772"));

    // Season without its own Bangumi ID falls back to `{series_bangumi_id}:{season_num}`.
    let season_fallback =
        resolve_remote_image_provider_ids(MediaType::Season, &empty, &series_ids, None, Some(2));
    assert_eq!(season_fallback.bangumi_id.as_deref(), Some("389772:2"));

    let season_direct = resolve_remote_image_provider_ids(
        MediaType::Season,
        &HashMap::from([("Bangumi".to_string(), "425998".to_string())]),
        &series_ids,
        None,
        Some(2),
    );
    assert_eq!(season_direct.bangumi_id.as_deref(), Some("425998"));

    let providers = [
        RemoteImageProvider::Bangumi,
        RemoteImageProvider::TheMovieDb,
    ];
    assert_eq!(
        remote_image_provider_descriptors(&providers, "Series"),
        vec![
            json!({ "Name": "Bangumi", "SupportedImages": ["Primary"] }),
            json!({ "Name": "TheMovieDb", "SupportedImages": ["Primary", "Backdrop", "Logo"] }),
        ]
    );
    assert_eq!(
        remote_image_provider_descriptors(&providers, "Episode"),
        vec![json!({ "Name": "TheMovieDb", "SupportedImages": ["Primary"] })]
    );
}

#[test]
fn bangumi_manual_identification_and_scrape_options() {
    let ids = normalize_manual_identification_provider_ids(&json!({
        " bangumi ": " 00400602 "
    }))
    .unwrap();
    assert_eq!(json!(ids), json!({ "Bangumi": "400602" }));
    assert!(manual_ids_for_target(ids.clone(), false).is_ok());
    assert!(manual_ids_for_target(ids.clone(), true).is_err());

    for bad in [
        json!({ "Bangumi": "0" }),
        json!({ "Bangumi": "-1" }),
        json!({ "Bangumi": "abc" }),
        json!({ "Bangumi": "400602:1" }),
    ] {
        assert!(matches!(
            normalize_manual_identification_provider_ids(&bad),
            Err(AppError::ValidationError(_))
        ));
    }

    assert_eq!(
        series_search_ids_for_child_fields("Season", None, Some(2), &ids).unwrap(),
        json!({ "Bangumi": "400602:2" })
    );
    assert_eq!(
        series_search_ids_for_child_fields("Episode", Some(1), Some(3), &ids).unwrap(),
        json!({ "Bangumi": "400602:1:3" })
    );

    assert!(is_bangumi_search_result(&json!({}), &ids));
    assert!(is_bangumi_search_result(
        &json!({ "SearchProviderName": "bgm.tv" }),
        &ManualProviderIds::new()
    ));

    let lib_opts = json!({
        "TypeOptions": [{
            "Type": "Series",
            "MetadataFetchers": ["TheMovieDb"],
            "MetadataFetcherOrder": ["TheMovieDb"],
            "ImageFetchers": ["TheMovieDb"],
            "ImageFetcherOrder": ["TheMovieDb"]
        }]
    });
    let mut series_opts = scrape_options_from_library_options(&lib_opts, "Series");
    include_bangumi_in_scrape_options(&mut series_opts, "Series");
    assert_eq!(
        series_opts.metadata_fetcher_order,
        ["Bangumi", "TheMovieDb"]
    );
    assert_eq!(series_opts.image_fetcher_order, ["Bangumi", "TheMovieDb"]);

    let mut episode_opts = scrape_options_from_library_options(&lib_opts, "Episode");
    include_bangumi_in_scrape_options(&mut episode_opts, "Episode");
    assert_eq!(
        episode_opts.metadata_fetcher_order,
        ["Bangumi", "TheMovieDb"]
    );
    assert_eq!(episode_opts.image_fetcher_order, ["TheMovieDb"]);
}

#[test]
fn remote_search_source_selection_scopes_bangumi_and_allows_explicit_filter() {
    use emby_metadata::provider::MediaType;

    let sources = ["TheMovieDb", "TheTvDb", "Bangumi"];
    let tmdb_only = vec!["TheMovieDb".into()];
    let pick = |order: &[String], media_type: MediaType, filter: Option<&str>| -> Vec<&str> {
        select_remote_search_indices(&sources, order, media_type, filter)
            .into_iter()
            .map(|idx| sources[idx])
            .collect()
    };

    // Unfiltered search stays strictly scoped to library metadata fetchers.
    assert_eq!(pick(&tmdb_only, MediaType::Series, None), ["TheMovieDb"]);
    assert_eq!(pick(&tmdb_only, MediaType::Movie, None), ["TheMovieDb"]);

    // Explicit Bangumi filter works even when the library has not checked Bangumi.
    assert_eq!(
        pick(&tmdb_only, MediaType::Series, Some("Bangumi")),
        ["Bangumi"]
    );
    assert_eq!(
        pick(&tmdb_only, MediaType::Movie, Some("bgm.tv")),
        ["Bangumi"]
    );
    assert_eq!(
        pick(&tmdb_only, MediaType::Season, Some("bgm")),
        ["Bangumi"]
    );
    assert!(pick(&tmdb_only, MediaType::Person, Some("Bangumi")).is_empty());

    // Configured library order including Bangumi is preserved without duplicates.
    let mixed = vec!["Bangumi".into(), "TheMovieDb".into(), "TheTVDB".into()];
    assert_eq!(
        pick(&mixed, MediaType::Series, None),
        ["Bangumi", "TheMovieDb", "TheTvDb"]
    );
    assert_eq!(
        pick(&mixed, MediaType::Series, Some("Bangumi")),
        ["Bangumi"]
    );
}
