use super::delete::*;
use super::download::*;
use super::dto::*;
use super::hierarchy::*;
use super::people::*;
use super::projection::*;
use super::query::*;
use super::update::restore_item_credits;
use super::user_data::*;
use emby_db::models::UserItemDataRow;
use emby_db::repo::items::ItemQuery;
use emby_dto::base_item::{BaseItemDto, BaseItemPerson};
use emby_dto::enums::MediaStreamType;
use emby_dto::media_source::MediaStream;
use serde_json::json;
use std::collections::HashMap;
use uuid::Uuid;

#[test]
fn recursive_library_query_keeps_requested_hierarchy_types() {
    let requested = vec!["Series".into(), "Season".into(), "Episode".into()];
    let mut query = ItemQuery {
        item_types: Some(requested.clone()),
        ..Default::default()
    };
    apply_library_item_type(&mut query, "tvshows", true);
    assert_eq!(query.item_types, Some(requested));
    assert!(query.item_type.is_none());
}

#[test]
fn direct_library_query_sets_only_the_root_item_type() {
    for (library_type, expected) in [
        ("tvshows", Some("Series")),
        ("movies", Some("Movie")),
        ("mixed", None),
    ] {
        let requested = vec!["Series".into(), "Season".into(), "Episode".into()];
        let mut query = ItemQuery {
            item_types: Some(requested.clone()),
            ..Default::default()
        };
        apply_library_item_type(&mut query, library_type, false);
        assert_eq!(query.item_type.as_deref(), expected);
        assert_eq!(query.item_types, Some(requested));
    }
}

#[test]
fn favorite_people_can_use_the_database_page_path() {
    let query = ItemQuery {
        is_favorite: Some(true),
        ..Default::default()
    };
    assert!(can_page_virtual_people_in_database(&query));
}

#[test]
fn favorite_box_set_query_is_recognized_as_favorite_only() {
    let query = ItemsQuery {
        include_item_types: Some("BoxSet".into()),
        filters: Some("IsFavorite".into()),
        ..Default::default()
    };
    assert!(is_box_set_only_request(&query));
    assert_eq!(requested_is_favorite(&query), Some(true));

    let non_favorite = ItemsQuery {
        include_item_types: Some("BoxSet".into()),
        is_favorite: Some(false),
        ..Default::default()
    };
    assert_eq!(requested_is_favorite(&non_favorite), Some(false));
}

#[test]
fn item_filters_preserve_precedence_and_canonical_type_order() {
    let filters = Some(" IsUnplayed, isplayed, IsFavorite, IsResumable ");
    assert_eq!(played_filter(None, filters), Some(true));
    assert_eq!(played_filter(Some(false), filters), Some(false));
    assert_eq!(favorite_filter(Some(false), filters), Some(false));
    assert_eq!(resumable_filter(Some(false), filters), Some(false));
    assert_eq!(resumable_filter(None, filters), Some(true));

    let (include, exclude, force_empty) = item_type_filters(
        Some(" movie,Series,EPISODE,,MOVIE "),
        Some("boxset, trailer"),
        Some("Video"),
    );
    assert_eq!(include, ["Movie", "Episode", "Movie"]);
    assert_eq!(exclude, ["BoxSet", "Trailer"]);
    assert!(!force_empty);
    assert!(item_type_filters(Some("Series"), None, Some("Video")).2);
}

#[test]
fn paged_items_envelope_distinguishes_count_only_and_empty_pages() {
    let count_only = paged_items_value(vec![], 12, Some(20), Some(0), None);
    assert_eq!(count_only, json!({ "Items": [], "TotalRecordCount": 12 }));
    let past_end = paged_items_value(vec![], 12, Some(20), Some(5), None);
    assert_eq!(past_end, empty_items_value());
    let disabled = paged_items_value(vec![json!({ "Id": "40" })], 12, None, None, Some(false));
    assert_eq!(
        disabled,
        json!({ "Items": [{ "Id": "40" }], "TotalRecordCount": 0 })
    );
}

#[test]
fn empty_page_total_matches_reference_emby_pagination() {
    let mut query = ItemsQuery {
        start_index: Some(1),
        limit: Some(1),
        ..Default::default()
    };
    assert_eq!(paged_total_record_count(&query, 42, 0), 0);
    assert_eq!(paged_total_record_count(&query, 42, 1), 42);

    query.limit = Some(0);
    assert_eq!(paged_total_record_count(&query, 42, 0), 42);
    query.limit = Some(-1);
    assert_eq!(paged_total_record_count(&query, 42, 0), 42);
    query.enable_total_record_count = Some(false);
    assert_eq!(paged_total_record_count(&query, 42, 1), 0);
}

#[test]
fn root_and_in_memory_pages_preserve_embys_distinct_total_rules() {
    let query = ItemsQuery {
        start_index: Some(3),
        limit: Some(1),
        ..Default::default()
    };
    assert_eq!(root_total_record_count(&query, 2, 0, false), 0);
    assert_eq!(root_total_record_count(&query, 2, 0, true), 2);

    let (page, total) =
        paginate_projected_items(vec![json!({ "Id": "1" }), json!({ "Id": "2" })], 3, Some(1));
    assert!(page.is_empty());
    assert_eq!(total, 2);
    assert_eq!(paged_total_record_count(&query, total, page.len()), 0);

    let count_only = ItemsQuery {
        start_index: Some(3),
        limit: Some(0),
        ..Default::default()
    };
    assert_eq!(paged_total_record_count(&count_only, total, 0), 2);
}

#[test]
fn movie_versions_share_a_presentation_key_by_canonical_entity() {
    let server_id = "20b52ebe-8276-49b5-b1ce-e76f4f2f31a0";
    let entity_id = 42_i64;

    let first = movie_entity_unique_key("80505", entity_id, "Movie", Some(server_id));
    let second = movie_entity_unique_key("80506", entity_id, "Movie", Some(server_id));

    assert_eq!(first, "p-linlang-Movie-42-20b52ebe827649b5b1cee76f4f2f31a0");
    assert_eq!(first, second);
}

#[test]
fn movie_presentation_key_uses_canonical_entity_identity() {
    let entity_id = 42_i64;

    assert_eq!(
        movie_entity_unique_key("episode-1", entity_id, "Episode", Some("server"),),
        "episode-1"
    );
    assert_eq!(
        movie_entity_unique_key("movie-1", entity_id, "Movie", Some("server")),
        "p-linlang-Movie-42-server"
    );
    assert_eq!(
        movie_entity_unique_key("movie-1", entity_id, "Movie", None),
        "p-linlang-Movie-42"
    );
    assert_eq!(
        movie_entity_unique_key("movie-1", 99, "Movie", Some("server")),
        "p-linlang-Movie-99-server"
    );
}

#[test]
fn tag_query_values_preserve_whitespace_but_not_empty_segments() {
    assert_eq!(
        csv_tag_values(Some("  noir ,drama,,  ")),
        vec!["  noir ", "drama", "  "]
    );
}

#[test]
fn download_disposition_matches_emby_path_encoding() {
    let value = attachment_header("电影\n\"test\".mkv");
    assert!(value.is_ascii());
    assert!(!value.contains('\n'));
    assert_eq!(
        value,
        "attachment; filename=\"%E7%94%B5%E5%BD%B1%0A%22test%22.mkv\""
    );
}

#[test]
fn remote_media_source_name_decodes_nested_cd2_target_path() {
    let target = "http://192.168.1.10:19798/static/http/192.168.1.10:19798/False/%2F115%2F%E5%BD%B1%E8%A7%86%E5%BA%93%2F%E7%94%B5%E5%BD%B1%2FF%2F%E6%B3%95%E5%9B%BD%E8%B4%A9%E6%AF%92%E7%BD%91%20%281971%29%20-%201080p.mkv";

    assert_eq!(
        display_media_source_name(target).as_deref(),
        Some("法国贩毒网 (1971) - 1080p")
    );
}

#[test]
fn local_media_source_name_keeps_literal_percent_sequences() {
    assert_eq!(
        display_media_source_name("/media/100%20real.mkv").as_deref(),
        Some("100%20real")
    );
}

#[test]
fn intro_queue_accepts_emby_numeric_item_ids() {
    use crate::resource_ids::is_well_formed_media_id;
    assert!(is_well_formed_media_id("13"));
    assert!(is_well_formed_media_id("-1"));
    assert!(!is_well_formed_media_id("not-an-item"));
}

#[test]
fn intro_debug_info_uses_the_public_numeric_item_id() {
    assert_eq!(
        intro_debug_info(127_864, "/media/episode.strm", 0, 411_691_542),
        json!({
            "Id": 127_864,
            "Path": "/media/episode.strm",
            "Start": 0,
            "End": 411_691_542,
        })
    );
}

#[test]
fn movie_browse_only_includes_optional_identity_fields_when_requested() {
    let keys = projection_keys(ItemProjection::Browse, None, "Movie", false);
    assert!(keys.contains("MediaType"));
    assert!(!keys.contains("UserData"));
    assert!(!keys.contains("ParentId"));
    assert!(!keys.contains("ProviderIds"));
    assert!(keys.contains("RunTimeTicks"));
    assert!(!keys.contains("PresentationUniqueKey"));

    let requested = projection_keys(
        ItemProjection::Browse,
        Some("ParentId,ProviderIds,PresentationUniqueKey"),
        "Movie",
        false,
    );
    assert!(requested.contains("ParentId"));
    assert!(requested.contains("ProviderIds"));
    assert!(requested.contains("PresentationUniqueKey"));

    let technical = projection_keys(
        ItemProjection::Browse,
        Some("Guid,VideoCodec,AudioCodec,AverageFrameRate,RealFrameRate"),
        "Movie",
        false,
    );
    for key in [
        "Guid",
        "VideoCodec",
        "AudioCodec",
        "AverageFrameRate",
        "RealFrameRate",
    ] {
        assert!(technical.contains(key), "missing {key}");
    }
}

#[test]
fn missing_production_year_is_not_projected_as_zero() {
    let item = BaseItemDto {
        item_type: Some("Series".into()),
        name: Some("No date".into()),
        ..Default::default()
    };
    let projected = project_item_dto(item, ItemProjection::Browse, Some("ProductionYear"), None);
    assert!(projected.get("ProductionYear").is_none());
}

#[test]
fn series_and_season_provider_ids_require_an_explicit_field() {
    for item_type in ["Series", "Season"] {
        let default_keys = projection_keys(ItemProjection::Browse, None, item_type, false);
        assert!(!default_keys.contains("ProviderIds"));
        let requested_keys = projection_keys(
            ItemProjection::Browse,
            Some("ProviderIds"),
            item_type,
            false,
        );
        assert!(requested_keys.contains("ProviderIds"));
    }
}

#[test]
fn played_percentage_matches_emby_unrounded_runtime_ratio() {
    assert_eq!(played_percentage(0, Some(100)), None);
    assert_eq!(played_percentage(25, Some(100)), Some(25.0));
    assert_eq!(
        played_percentage(1_092_992_000, Some(21_859_840_000)),
        Some(5.0)
    );
    assert_eq!(played_percentage(10, None), None);
}

#[test]
fn integral_played_percentage_serializes_as_an_emby_integer() {
    let user_data = UserItemDataRow {
        user_id: Uuid::nil(),
        data_key: format!("entity:{}", Uuid::nil()),
        playback_position_ticks: 50,
        play_count: 1,
        is_favorite: false,
        hide_from_resume: false,
        played: false,
        last_played_date: None,
        rating: None,
    };

    assert_eq!(
        user_data_json(&user_data, Some(100))["PlayedPercentage"],
        50
    );
}

#[test]
fn synthetic_primary_parent_thumb_is_not_exposed() {
    assert_eq!(
        canonical_parent_thumb(
            Some("series-id".into()),
            Some("primary-tag".into()),
            Some("primary-tag"),
        ),
        (None, None)
    );
    assert_eq!(
        canonical_parent_thumb(
            Some("series-id".into()),
            Some("thumb-tag".into()),
            Some("primary-tag"),
        ),
        (Some("series-id".into()), Some("thumb-tag".into()))
    );
}

#[test]
fn user_episode_browse_includes_navigation_and_user_state() {
    let keys = projection_keys(ItemProjection::Browse, None, "Episode", true);
    for key in [
        "UserData",
        "IndexNumber",
        "ParentIndexNumber",
        "SeasonId",
        "SeasonName",
        "SeriesId",
        "SeriesName",
        "ParentThumbImageTag",
        "ParentThumbItemId",
    ] {
        assert!(keys.contains(key), "missing {key}");
    }
    assert!(!keys.contains("PremiereDate"));
    assert!(!keys.contains("RunTimeTicks"));
}

#[test]
fn show_episode_browse_includes_premiere_date_and_runtime() {
    let keys = projection_keys(ItemProjection::ShowBrowse, None, "Episode", true);
    assert!(keys.contains("PremiereDate"));
    assert!(keys.contains("RunTimeTicks"));
}

#[test]
fn episode_browse_ignores_runtime_ticks_like_reference() {
    let browse = projection_keys(
        ItemProjection::Browse,
        Some("RuntimeTicks"),
        "Episode",
        true,
    );
    assert!(!browse.contains("RunTimeTicks"));

    let show_browse = projection_keys(
        ItemProjection::ShowBrowse,
        Some("RunTimeTicks"),
        "Episode",
        true,
    );
    assert!(show_browse.contains("RunTimeTicks"));
}

#[test]
fn projection_preserves_field_aliases_and_episode_exceptions() {
    let fields = Some("Size, BasicSyncInfo, Tagline, Runtime, PrimaryImageAspectRatio");
    let latest = projection_keys(ItemProjection::Latest, fields, "Episode", false);
    assert!(latest.contains("SupportsSync"));
    assert!(latest.contains("Taglines"));
    assert!(latest.contains("RunTimeTicks"));
    assert!(!latest.contains("Size"));
    assert!(!latest.contains("PrimaryImageAspectRatio"));
    let suggestions = projection_keys(ItemProjection::Suggestions, fields, "Episode", false);
    assert!(suggestions.contains("PrimaryImageAspectRatio"));
    assert!(suggestions.contains("PremiereDate"));
    assert!(!suggestions.contains("UserData"));
    let ancestor = projection_keys(ItemProjection::Ancestor, fields, "Episode", true);
    assert!(!ancestor.contains("SupportsSync"));
    assert!(!ancestor.contains("UserData"));
}

#[test]
fn media_stream_request_includes_emby_companion_fields() {
    let keys = projection_keys(ItemProjection::Browse, Some("MediaStreams"), "Movie", true);
    for key in [
        "MediaStreams",
        "MediaSources",
        "Size",
        "Container",
        "RunTimeTicks",
        "Bitrate",
    ] {
        assert!(keys.contains(key), "missing {key}");
    }
}

#[test]
fn media_stream_language_fields_follow_reference_shape() {
    let streams = normalize_media_streams(vec![
        MediaStream {
            index: 0,
            stream_type: Some(MediaStreamType::Video),
            codec: Some("h264".into()),
            ..Default::default()
        },
        MediaStream {
            index: 1,
            stream_type: Some(MediaStreamType::Audio),
            codec: Some("aac".into()),
            language: Some("chi".into()),
            ..Default::default()
        },
    ]);
    let json = serde_json::to_value(&streams).unwrap();
    let values = json.as_array().unwrap();

    assert!(
        !values[0]
            .as_object()
            .unwrap()
            .contains_key("DisplayLanguage")
    );
    assert!(!values[0].as_object().unwrap().contains_key("Language"));
    assert_eq!(values[1]["Language"], "chi");
    assert_eq!(values[1]["DisplayLanguage"], "Chinese");
}

#[test]
fn aac_lc_display_title_uses_codec_name_like_emby() {
    let streams = normalize_media_streams(vec![MediaStream {
        index: 0,
        stream_type: Some(MediaStreamType::Audio),
        codec: Some("aac".into()),
        profile: Some("LC".into()),
        channels: Some(2),
        channel_layout: Some("stereo".into()),
        ..Default::default()
    }]);

    assert_eq!(streams[0].display_title.as_deref(), Some("AAC stereo"));
}

#[test]
fn series_search_includes_reference_search_fields_without_chapters() {
    let keys = projection_keys(ItemProjection::Search, Some("Chapters"), "Series", true);
    assert!(keys.contains("ProviderIds"));
    assert!(keys.contains("RunTimeTicks"));
    assert!(!keys.contains("Chapters"));
}

#[test]
fn detail_projection_keeps_emby_core_rating_fields_without_requesting_them() {
    let keys = projection_keys(ItemProjection::Detail, Some("ShareLevel"), "Movie", true);
    for key in [
        "CommunityRating",
        "CriticRating",
        "OfficialRating",
        "ProductionLocations",
    ] {
        assert!(keys.contains(key), "missing {key}");
    }
}

#[test]
fn person_detail_projection_does_not_leak_generic_media_fields() {
    let keys = projection_keys(ItemProjection::Detail, None, "Person", true);
    for key in [
        "DateModified",
        "SortName",
        "ForcedSortName",
        "Overview",
        "PremiereDate",
        "ProductionLocations",
        "ProductionYear",
        "PresentationUniqueKey",
        "ProviderIds",
    ] {
        assert!(keys.contains(key), "missing person detail key {key}");
    }
    for key in ["Chapters", "MediaSources", "MediaStreams", "Path", "People"] {
        assert!(!keys.contains(key), "leaked media detail key {key}");
    }
}

#[test]
fn optional_sort_keeps_missing_values_last_in_both_directions() {
    use std::cmp::Ordering;

    for descending in [false, true] {
        assert_eq!(
            compare_optional(Some("a"), None, descending),
            Ordering::Less
        );
        assert_eq!(
            compare_optional(None, Some(1), descending),
            Ordering::Greater
        );
        assert_eq!(
            compare_optional(Some(f64::NAN), Some(1.0), descending),
            Ordering::Equal
        );
    }
}

#[test]
fn mixed_page_sorts_before_slicing_and_applies_each_projection() {
    let item = |kind: &str, year| BaseItemDto {
        item_type: Some(kind.into()),
        production_year: Some(year),
        is_folder: Some(false),
        ..Default::default()
    };
    let query = ItemsQuery {
        sort_by: Some("ProductionYear".into()),
        sort_order: Some("Descending".into()),
        start_index: Some(1),
        limit: Some(2),
        ..Default::default()
    };
    let page = sorted_projected_page(
        [
            (item("Movie", 2000), ItemProjection::Browse),
            (item("Movie", 2020), ItemProjection::Browse),
            (item("Person", 2010), ItemProjection::Person),
        ],
        &query,
    );
    assert_eq!(page.len(), 2);
    assert_eq!(page[0]["Type"], "Person");
    assert!(page[0].get("IsFolder").is_none());
    assert_eq!(page[1]["Type"], "Movie");
    assert_eq!(page[1]["IsFolder"], false);
    assert!(page.iter().all(|item| item.get("ProductionYear").is_none()));
}

#[test]
fn virtual_people_apply_provider_presence_and_exact_provider_filters() {
    let person = BaseItemDto {
        provider_ids: Some(HashMap::from([("tmdb".into(), "123".into())])),
        ..Default::default()
    };
    let tmdb_present = ItemQuery {
        provider_id_presence: vec![("Tmdb".into(), true)],
        ..Default::default()
    };
    assert!(virtual_person_matches_item_query(&person, &tmdb_present));

    let tvdb_missing = ItemQuery {
        provider_id_presence: vec![("Tvdb".into(), false)],
        ..Default::default()
    };
    assert!(virtual_person_matches_item_query(&person, &tvdb_missing));

    let wrong_provider = ItemQuery {
        any_provider_id_equals: Some(vec![("Tmdb".into(), "456".into())]),
        ..Default::default()
    };
    assert!(!virtual_person_matches_item_query(&person, &wrong_provider));
}

#[test]
fn state_filters_parse_and_do_not_take_the_root_folder_shortcut() {
    let parsed: ItemsQuery = serde_urlencoded::from_str(
            "HasParentalRating=true&IsSpecialSeason=false&IsUnaired=true&IsHD=false&IsLocked=true&HasTrailer=false&Is3D=false",
        )
        .unwrap();
    let mut query = ItemQuery::default();
    apply_metadata_item_filters(&parsed, &mut query).unwrap();

    assert_eq!(query.has_parental_rating, Some(true));
    assert_eq!(query.is_special_season, Some(false));
    assert_eq!(query.is_unaired, Some(true));
    assert_eq!(query.is_hd, Some(false));
    assert_eq!(query.is_locked, Some(true));
    assert!(!query.force_empty);
    assert!(!is_root_items_request(&parsed, false));
}

#[test]
fn user_non_recursive_items_requests_keep_emby_root_browse_mode() {
    for raw in [
        "IncludeItemTypes=Movie",
        "SearchTerm=DOTA",
        "IsFavorite=true",
        "HasTmdbId=true",
        "LibraryId=00000000-0000-0000-0000-000000000000",
        "IsFolder=false",
        "ListItemIds=1",
    ] {
        let query: ItemsQuery = serde_urlencoded::from_str(raw).unwrap();
        assert!(is_user_root_items_request(&query, false), "{raw}");
    }

    {
        let raw = "Ids=1";
        let query: ItemsQuery = serde_urlencoded::from_str(raw).unwrap();
        assert!(!is_user_root_items_request(&query, false), "{raw}");
    }

    let recursive: ItemsQuery = serde_urlencoded::from_str("IncludeItemTypes=Movie").unwrap();
    assert!(!is_user_root_items_request(&recursive, true));
}

#[test]
fn global_items_ids_reserve_emby_system_roots() {
    let requested = parse_requested_item_ids(Some("2,1,1,999999999")).unwrap();
    assert!(requested.has_system_roots());
    assert_eq!(requested.resources, vec![999_999_999]);

    let aggregate_only: ItemsQuery =
        serde_urlencoded::from_str("IncludeItemTypes=AggregateFolder").unwrap();
    assert!(system_root_matches_items_query(
        SystemRootItem::Aggregate,
        &aggregate_only
    ));
    assert!(!system_root_matches_items_query(
        SystemRootItem::User,
        &aggregate_only
    ));

    let not_a_folder: ItemsQuery = serde_urlencoded::from_str("IsFolder=false").unwrap();
    assert!(!system_root_matches_items_query(
        SystemRootItem::Aggregate,
        &not_a_folder
    ));
}

#[test]
fn global_root_applies_include_type_before_folder_state() {
    let mut folders = vec![json!({ "Type": "Folder" })];

    let movie_only: ItemsQuery = serde_urlencoded::from_str("IncludeItemTypes=Movie").unwrap();
    filter_global_root_items(&mut folders, &movie_only);
    assert!(folders.is_empty());

    let mut folders = vec![json!({ "Type": "Folder" })];
    let folder_with_exclusion: ItemsQuery =
        serde_urlencoded::from_str("IncludeItemTypes=Folder&ExcludeItemTypes=Folder").unwrap();
    filter_global_root_items(&mut folders, &folder_with_exclusion);
    assert_eq!(folders.len(), 1);

    let mut folders = vec![json!({ "Type": "Folder" })];
    let not_folder: ItemsQuery = serde_urlencoded::from_str("IsFolder=false").unwrap();
    filter_global_root_items(&mut folders, &not_folder);
    assert!(folders.is_empty());

    let mut folders = vec![json!({ "Type": "Folder" })];
    let excluded_folder: ItemsQuery =
        serde_urlencoded::from_str("ExcludeItemTypes=Folder").unwrap();
    filter_global_root_items(&mut folders, &excluded_folder);
    assert!(folders.is_empty());

    let page: ItemsQuery = serde_urlencoded::from_str("Limit=1").unwrap();
    assert_eq!(root_folder_total(4, &page), 4);
    assert_eq!(root_folder_total(4, &movie_only), 0);
}

#[test]
fn unbacked_items_service_flags_follow_reference_null_and_false_rules() {
    let nullable: ItemsQuery = serde_urlencoded::from_str("IsMovie=false").unwrap();
    let mut nullable_query = ItemQuery::default();
    apply_metadata_item_filters(&nullable, &mut nullable_query).unwrap();
    assert!(nullable_query.force_empty);

    let missing_capability: ItemsQuery =
        serde_urlencoded::from_str("HasTrailer=true&Is3D=false").unwrap();
    let mut required_query = ItemQuery::default();
    apply_metadata_item_filters(&missing_capability, &mut required_query).unwrap();
    assert!(required_query.force_empty);

    let false_capabilities: ItemsQuery = serde_urlencoded::from_str(
            "HasThemeSong=false&HasThemeVideo=false&HasSpecialFeature=false&HasTrailer=false&Is3D=false",
        )
        .unwrap();
    let mut false_query = ItemQuery::default();
    apply_metadata_item_filters(&false_capabilities, &mut false_query).unwrap();
    assert!(!false_query.force_empty);
}

#[test]
fn hd_state_uses_video_width_not_height() {
    assert_eq!(is_emby_hd_width(Some(1280)), Some(true));
    assert_eq!(is_emby_hd_width(Some(1279)), Some(false));
    // Real Emby returns IsHD=false for vertical 1080x1920 material.
    assert_eq!(is_emby_hd_width(Some(1080)), Some(false));
    assert_eq!(is_emby_hd_width(None), None);
}

#[test]
fn virtual_people_follow_the_observed_state_filter_rules() {
    let person = BaseItemDto {
        premiere_date: Some(
            (chrono::Utc::now() - chrono::Duration::days(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        ),
        ..Default::default()
    };

    // Emby leaves Person results unchanged for HasParentalRating.
    for expected in [true, false] {
        let query = ItemQuery {
            has_parental_rating: Some(expected),
            ..Default::default()
        };
        assert!(virtual_person_matches_item_query(&person, &query));
    }

    assert!(virtual_person_matches_item_query(
        &person,
        &ItemQuery {
            is_unaired: Some(false),
            ..Default::default()
        }
    ));
    assert!(!virtual_person_matches_item_query(
        &person,
        &ItemQuery {
            is_unaired: Some(true),
            ..Default::default()
        }
    ));
    assert!(!virtual_person_matches_item_query(
        &person,
        &ItemQuery {
            is_special_season: Some(false),
            ..Default::default()
        }
    ));
}

#[test]
fn latest_type_selection_matches_reference_grouping_rules() {
    assert_eq!(
        latest_item_types(None, false, &["Movie".into(), "Episode".into()], true),
        vec!["Movie", "Series"]
    );
    assert_eq!(
        latest_item_types(None, false, &["Episode".into(), "Series".into()], false),
        vec!["Episode"]
    );
    assert_eq!(
        latest_item_types(Some("tvshows"), false, &["Movie".into()], true),
        vec!["Series"]
    );
    assert_eq!(
        latest_item_types(Some("tvshows"), false, &["Movie".into()], false),
        Vec::<String>::new()
    );
    assert_eq!(latest_item_types(None, true, &[], true), vec!["Series"]);
    assert_eq!(
        latest_item_types(None, true, &["Movie".into()], false),
        Vec::<String>::new()
    );
}

#[test]
fn episode_people_follow_emby_guest_star_shape() {
    let people = normalize_people_for_item(
        "Episode",
        vec![
            BaseItemPerson {
                name: Some("Actor With Image".into()),
                id: Some("tmdb-person-213083".into()),
                public_id: Some("60278".into()),
                person_type: Some("Actor".into()),
                primary_image_tag: Some("tag".into()),
                ..Default::default()
            },
            BaseItemPerson {
                name: Some("Crew Without Image".into()),
                id: Some("tmdb-person-3024239".into()),
                person_type: Some("Director".into()),
                ..Default::default()
            },
        ],
    );

    assert_eq!(people.len(), 1);
    assert_eq!(people[0].id.as_deref(), Some("60278"));
    assert_eq!(people[0].person_type.as_deref(), Some("GuestStar"));
}

#[test]
fn episode_edit_restores_cast_and_keeps_only_omitted_hidden_credits() {
    let stored = json!([
        {"Id":"tmdb-person-1","Name":"Lead","Type":"Actor","Role":"First",
         "PublicId":"51","PrimaryImageTag":"tag","SortOrder":3,"ProviderIds":{"Tmdb":"1"}},
        {"Id":"tmdb-person-2","Name":"Crew","Type":"Director","Role":"Director"},
        {"Id":"tmdb-person-1","Name":"Lead","Type":"GuestStar","Role":"Second",
         "PublicId":"51","PrimaryImageTag":"tag"},
        {"Id":"tmdb-person-3","Name":"Removed","Type":"Actor","PrimaryImageTag":"old"}
    ]);
    let incoming = [
        json!({"Id":51,"Name":"Lead","Type":"GuestStar","Role":"Second"}),
        json!({"Id":"51","Name":"Lead","Type":"GuestStar","Role":"Edited","PublicId":"bad"}),
        json!({"Id":"tmdb-person-4","Name":"New","Type":"GuestStar"}),
    ];
    let ids = HashMap::from([(51, "tmdb-person-1".into())]);
    let restored = restore_item_credits("Episode", &stored, &incoming, &ids).unwrap();
    assert_eq!(restored[0], stored[2]);
    assert_eq!(restored[1], stored[1]);
    let mut edited = stored[0].clone();
    edited["Role"] = json!("Edited");
    assert_eq!(restored[2], edited);
    assert_eq!(restored[3], incoming[2]);
    assert_eq!(restored.as_array().unwrap().len(), 4);
    assert_eq!(
        restore_item_credits("Episode", &stored, &[], &ids).unwrap(),
        json!([stored[1]])
    );
    assert_eq!(
        restore_item_credits("Movie", &stored, &[], &ids).unwrap(),
        json!([])
    );
}

#[test]
fn people_edit_recovers_fallback_id_and_explicitly_updates_hidden_credit() {
    let stored = json!([
        {"Id":"tmdb-person-1","Name":"Cast","Type":"Actor","PrimaryImageTag":"tag"},
        {"Id":"tmdb-person-2","Name":"Crew","Type":"Director","Role":"Old","SortOrder":7}
    ]);
    let projected =
        normalize_people_for_item("Episode", serde_json::from_value(stored.clone()).unwrap());
    let incoming = [
        serde_json::to_value(&projected[0]).unwrap(),
        json!({"Id":"tmdb-person-2","Type":"Director","Role":"New"}),
    ];
    let restored = restore_item_credits("Episode", &stored, &incoming, &HashMap::new()).unwrap();
    assert_eq!(restored[0], stored[0]);
    assert_eq!(restored[1]["Role"], "New");
    assert_eq!(restored[1]["SortOrder"], 7);
    assert_eq!(restored.as_array().unwrap().len(), 2);
    let unknown = [json!({"Id":"99"})];
    assert!(restore_item_credits("Movie", &stored, &unknown, &HashMap::new()).is_err());
}

#[test]
fn people_edit_recovers_an_alias_issued_before_projection() {
    let mut stored = json!([
        {"Id":"tmdb-person-1","Name":"Cast","Type":"Actor","PrimaryImageTag":"old"}
    ]);
    let projected =
        normalize_people_for_item("Episode", serde_json::from_value(stored.clone()).unwrap());
    let mut posted = serde_json::to_value(&projected[0]).unwrap();
    assert!(posted["Id"].as_str().unwrap().starts_with("person-"));
    posted["Role"] = json!("Pilot");

    stored[0]["PublicId"] = json!("51");
    stored[0]["PrimaryImageTag"] = json!("new");
    let restored = restore_item_credits("Episode", &stored, &[posted], &HashMap::new()).unwrap();
    stored[0]["Role"] = json!("Pilot");
    assert_eq!(restored, stored);
}

#[test]
fn person_public_id_uses_cached_wire_id_without_exposing_identity() {
    let tmdb = BaseItemPerson {
        id: Some("tmdb-person-213083".into()),
        public_id: Some("60278".into()),
        ..Default::default()
    };
    assert_eq!(public_person_id(&tmdb).as_deref(), Some("60278"));
    let value = serde_json::to_value(&tmdb).unwrap();
    assert!(value.get("PublicId").is_none());
}

#[test]
fn person_without_cached_wire_id_is_not_mapped_to_an_unrelated_item() {
    let mut person = BaseItemPerson {
        name: Some("Masako Nozawa".into()),
        id: Some("tmdb-person-213083".into()),
        ..Default::default()
    };
    rewrite_person_public_id(&mut person);
    let wire_id = person
        .id
        .as_deref()
        .expect("wire person Id must remain a non-null string for strict clients");
    assert!(wire_id.starts_with("person-"));
    assert_ne!(wire_id, "tmdb-person-213083");
    assert!(
        wire_id.parse::<i64>().is_err(),
        "fallback wire person Id must not collide with decimal media public IDs"
    );

    let serialized = serde_json::to_value(&person).unwrap();
    assert_eq!(
        serialized.get("Id").and_then(serde_json::Value::as_str),
        Some(wire_id)
    );
}

#[test]
fn normalize_people_for_item_guarantees_non_empty_string_ids_and_drops_empty_credits() {
    let people = normalize_people_for_item(
        "Series",
        vec![
            BaseItemPerson {
                name: Some("Unprojected Actor".into()),
                id: Some("tmdb-person-42".into()),
                person_type: Some("Actor".into()),
                ..Default::default()
            },
            BaseItemPerson {
                name: Some("Name Only Actor".into()),
                person_type: Some("Actor".into()),
                ..Default::default()
            },
            BaseItemPerson {
                person_type: Some("Actor".into()),
                ..Default::default()
            },
        ],
    );

    assert_eq!(people.len(), 2);
    for person in &people {
        let id = person.id.as_deref().expect("every wire person needs an Id");
        assert!(id.starts_with("person-"));
        assert!(id.parse::<i64>().is_err());
    }
}

#[test]
fn person_provider_ids_match_emby_tmdb_casing() {
    let provider_ids = person_provider_ids_for_emby(Some(HashMap::from([
        ("Tmdb".into(), "193".into()),
        ("Tvdb".into(), "123".into()),
        ("Imdb".into(), "nm0000432".into()),
    ])))
    .unwrap();

    assert_eq!(provider_ids.get("tmdb").map(String::as_str), Some("193"));
    assert_eq!(provider_ids.get("Tvdb").map(String::as_str), Some("123"));
    assert_eq!(
        provider_ids.get("Imdb").map(String::as_str),
        Some("nm0000432")
    );
    assert!(!provider_ids.contains_key("Tmdb"));
}

#[test]
fn person_type_filter_accepts_emby_episode_guest_star_alias() {
    let values = person_type_filter_values(Some("GuestStar"));
    assert!(values.iter().any(|value| value == "GuestStar"));
    assert!(values.iter().any(|value| value == "Actor"));

    let director = person_type_filter_values(Some("Director"));
    assert_eq!(director, vec!["Director"]);
}

#[test]
fn disabled_download_policy_overrides_item_download_capability() {
    let mut item = BaseItemDto {
        can_download: Some(true),
        ..Default::default()
    };
    apply_download_capability(&mut item, false);
    assert_eq!(item.can_download, Some(false));

    let mut unavailable_item = BaseItemDto {
        can_download: Some(false),
        ..Default::default()
    };
    apply_download_capability(&mut unavailable_item, true);
    assert_eq!(unavailable_item.can_download, Some(false));
}

#[test]
fn requested_resource_positions_keep_the_first_duplicate() {
    let first = 10_i64;
    let second = 11_i64;
    let positions = requested_resource_positions(&[first, second, first]);
    assert_eq!(positions.get(&first), Some(&0));
    assert_eq!(positions.get(&second), Some(&1));
}

#[test]
fn server_collections_are_visible_but_other_users_private_collections_are_not() {
    let viewer = Uuid::new_v4();
    let other_user = Uuid::new_v4();
    let visible_to_user = |owner: Option<Uuid>| owner.is_none() || owner == Some(viewer);
    assert!(visible_to_user(None));
    assert!(visible_to_user(Some(viewer)));
    assert!(!visible_to_user(Some(other_user)));
}

#[tokio::test]
async fn deep_delete_removes_only_a_regular_local_strm_target() {
    let root = std::env::temp_dir().join(format!("linlang-deep-delete-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let target = root.join("movie.mkv");
    let strm = root.join("movie.strm");
    tokio::fs::write(&target, b"media").await.unwrap();
    tokio::fs::write(&strm, format!("{}\n", target.display()))
        .await
        .unwrap();

    remove_deep_strm_target_file(strm.to_string_lossy().as_ref())
        .await
        .unwrap();

    assert!(!target.exists());
    assert!(strm.exists());
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[test]
fn catalog_cache_scope_sorts_without_normalizing_or_deduplicating_tags() {
    use crate::routes::access::{TagVisibilityPolicy, UserAccessContext};

    let access = UserAccessContext {
        is_admin: false,
        can_download: true,
        visible_library_ids: vec![30, 10, 30],
        parental_rating_limit: Some(12),
        tag_visibility_policy: Some(TagVisibilityPolicy {
            tags: vec!["z".into(), "A".into(), "A".into()],
            inclusive: true,
        }),
    };
    let types = ["series".into(), "movie".into(), "movie".into()];
    let scope = catalog_cache_key_fragment(&access, None, false, Some(&types));
    let libraries = crate::state::hash_id_list(&[10, 30, 30]);
    assert_eq!(
        scope,
        format!(
            "libraries={libraries}:parent=:recursive=false:types=movie,movie,series:rating=Some(12):tags=A,A,z:inc=true"
        )
    );
}

#[test]
fn user_items_page_cache_key_bypasses_random_sort() {
    let user_id = Uuid::new_v4();
    let parent_id = Uuid::new_v4().to_string();
    let make = |sort_by: &str| ItemsQuery {
        parent_id: Some(parent_id.clone()),
        recursive: Some(true),
        limit: Some(20),
        start_index: Some(0),
        sort_by: Some(sort_by.into()),
        ..Default::default()
    };
    assert!(user_items_page_cache_key(user_id, &make("SortName"), true, true).is_some());
    assert!(
        user_items_page_cache_key(user_id, &make("Random"), true, true).is_none(),
        "SortBy=Random must never be cached"
    );
    assert!(
        user_items_page_cache_key(user_id, &make("DateCreated,random"), true, true).is_none(),
        "Any SortBy clause containing Random must bypass page cache"
    );
}

#[test]
fn can_page_virtual_people_in_database_rejects_non_sql_sorts_and_exclude_ids() {
    let mut query = ItemQuery::default();
    assert!(can_page_virtual_people_in_database(&query));

    query.sort_by = Some("DateCreated".into());
    assert!(can_page_virtual_people_in_database(&query));

    query.sort_by = Some("CommunityRating".into());
    assert!(
        !can_page_virtual_people_in_database(&query),
        "SQL person paging only supports Name/SortName/DateCreated ordering"
    );

    query.sort_by = Some("SortName".into());
    query.exclude_ids = Some(vec![10]);
    assert!(
        !can_page_virtual_people_in_database(&query),
        "ExcludeItemIds must disable unfiltered SQL person paging"
    );
}
