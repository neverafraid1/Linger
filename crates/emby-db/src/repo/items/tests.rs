use super::query::{
    ItemQuery, MAX_ITEM_QUERY_LIMIT, compact_library_total_type, effective_item_query_limit,
    escaped_substring_pattern, item_query_can_include_series,
};
use super::write::normalized_community_rating;
use super::{
    inherited_official_rating_sql, inherited_parental_rating_value_sql,
    matches_inherited_parental_rating_limit, matches_parental_rating_limit, parental_rating_value,
};
use uuid::Uuid;

#[test]
fn search_patterns_treat_sql_wildcards_as_literal_text() {
    assert_eq!(escaped_substring_pattern(r"100%_A\B"), r"%100\%\_a\\b%");
}

#[test]
fn raw_search_keeps_bigrams_verbatim_and_escapes_each_like_pattern() {
    let term = r"100%_A\B";
    for (escape, expected) in [
        (
            escaped_substring_pattern as fn(&str) -> String,
            r"%100\%\_a\\b%",
        ),
        (crate::repo::escape_like_substring, r"%100\%\_A\\B%"),
    ] {
        let mut patterns = crate::repo::search_patterns(term, false, escape);
        let first = patterns.next().map(|p| (p.term, p.pattern, p.raw));
        assert_eq!(first, Some((term.to_owned(), expected.to_owned(), true)));
        assert!(patterns.next().is_none());
    }
}

#[test]
fn positional_policy_keeps_slots_and_inclusive_index_guards() {
    use crate::repo::positional_policy_filter;

    let input = ["  Family ".to_owned(), " ".to_owned()];
    let (tags, inclusive) = positional_policy_filter("ep", 8, Some(&input), true);
    assert_eq!(tags, Some(vec!["family".to_owned()]));
    assert!(inclusive.contains("$8::INTEGER"));
    assert!(inclusive.contains("$10::BOOLEAN"));
    assert!(inclusive.contains("jsonb_typeof(ep.tags) = 'array'"));
    assert!(inclusive.contains("ep.tags <> '[]'::jsonb"));
    assert!(inclusive.contains("linlang_normalized_text_array(ep.tags) ?| $9"));

    let (_, exclusive) = positional_policy_filter("ep", 8, Some(&input), false);
    assert!(exclusive.contains("NOT (linlang_normalized_text_array(ep.tags) ?| $9)"));
    let (tags, absent) = positional_policy_filter("ep", 8, Some(&input[1..]), true);
    assert!(tags.is_none());
    assert!(absent.contains("$9::TEXT[] IS NULL"));
    assert!(absent.contains("$10::BOOLEAN"));
}

#[test]
fn insert_json_defaults_keep_lists_maps_and_extra_data_distinct() {
    let item = super::MediaItemInsert::empty_json_defaults();
    for list in [
        item.media_sources,
        item.media_streams,
        item.backdrop_image_tags,
        item.people,
        item.genres,
        item.studios,
        item.tags,
        item.chapters,
        item.external_urls,
        item.remote_trailers,
        item.locked_fields,
    ] {
        assert_eq!(list, serde_json::json!([]));
    }
    assert_eq!(item.provider_ids, serde_json::json!({}));
    assert_eq!(item.image_tags, serde_json::json!({}));
    assert!(item.extra_data.is_null());
}

#[test]
fn item_query_omits_limit_when_the_client_did_not_page() {
    let mut query = ItemQuery {
        limit: Some(12_000),
        ..Default::default()
    };
    assert_eq!(effective_item_query_limit(&query), Some(12_000));

    query.limit = Some(i64::MAX);
    assert_eq!(
        effective_item_query_limit(&query),
        Some(MAX_ITEM_QUERY_LIMIT)
    );
    query.limit = Some(-1);
    assert_eq!(effective_item_query_limit(&query), Some(0));
    query.limit = None;
    assert_eq!(effective_item_query_limit(&query), None);
}

#[test]
fn compact_library_total_is_only_used_for_unfiltered_grouped_browses() {
    let mut query = ItemQuery {
        library_id: Some(10),
        item_type: Some("Movie".into()),
        is_folder: Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    assert_eq!(compact_library_total_type(&query), Some("Movie"));

    // UserId alone only controls DTO user data. It does not alter the
    // media result set unless one of the state filters below is present.
    query.user_id = Some(Uuid::new_v4());
    assert_eq!(compact_library_total_type(&query), Some("Movie"));

    query.collection_id = Some(20);
    assert_eq!(compact_library_total_type(&query), None);
    assert!(!super::query::can_use_entity_primary_version_fast_path(
        &query, true
    ));
    query.collection_id = None;

    query.name_contains = Some("iron man".into());
    assert_eq!(compact_library_total_type(&query), None);

    query.name_contains = None;
    query.name_less_than = Some("A".into());
    assert_eq!(compact_library_total_type(&query), None);

    query.name_less_than = None;
    query.max_premiere_date = Some(chrono::Utc::now());
    assert_eq!(compact_library_total_type(&query), None);

    query.max_premiere_date = None;
    query.audio_codecs = Some(vec!["aac".into()]);
    assert_eq!(compact_library_total_type(&query), None);

    query.audio_codecs = None;
    query.subtitle_codecs = Some(vec!["subrip".into()]);
    assert_eq!(compact_library_total_type(&query), None);

    query.subtitle_codecs = None;
    query.item_type = Some("Video".into());
    assert_eq!(compact_library_total_type(&query), None);
}

#[test]
fn person_filter_skips_series_child_lookup_for_episode_only_requests() {
    let mut query = ItemQuery {
        item_types: Some(vec!["Episode".into()]),
        ..Default::default()
    };
    assert!(!item_query_can_include_series(&query));

    query.item_types = Some(vec!["Series".into(), "Episode".into()]);
    assert!(item_query_can_include_series(&query));
}

#[test]
fn entity_primary_version_fast_path_guards_version_filters_and_sorts() {
    use super::query::{can_use_entity_primary_version_fast_path, item_query_is_catalog_only};

    let mut query = ItemQuery {
        item_types: Some(vec!["Movie".into(), "Series".into()]),
        sort_by: Some("DateCreated".into()),
        collapse_media_versions: true,
        ..Default::default()
    };
    assert!(can_use_entity_primary_version_fast_path(&query, true));
    assert!(!can_use_entity_primary_version_fast_path(&query, false));
    assert!(item_query_is_catalog_only(&query));

    query.name_contains = Some("三体".into());
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.sort_by = Some("Runtime".into());
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.sort_by = Some("Runtime,SortName".into());
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.sort_by = Some("DatePlayed,SortName".into());
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.sort_by = Some("DateLastContentAdded,SortName".into());
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.sort_by = Some("DateCreated,SortName".into());
    query.audio_codecs = Some(vec!["aac".into()]);
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.audio_codecs = None;
    query.subtitle_codecs = Some(vec!["ass".into()]);
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.subtitle_codecs = None;
    query.is_hd = Some(true);
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    query.is_hd = None;
    query.user_id = Some(uuid::Uuid::new_v4());
    query.is_played = Some(false);
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.is_played = None;
    query.is_favorite = Some(true);
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.is_favorite = None;
    query.is_resumable = Some(false);
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.is_resumable = None;
    query.user_id = None;
    query.item_types = Some(vec!["Series".into()]);
    assert!(item_query_is_catalog_only(&query));

    query.item_types = Some(vec!["Video".into()]);
    assert!(!can_use_entity_primary_version_fast_path(&query, true));
}

#[test]
fn keeps_emby_scale_community_ratings() {
    assert_eq!(normalized_community_rating(Some(0.0)), Some(0.0));
    assert_eq!(normalized_community_rating(Some(7.5)), Some(7.5));
    assert_eq!(normalized_community_rating(Some(10.0)), Some(10.0));
}

#[test]
fn drops_non_emby_scale_community_ratings() {
    assert_eq!(normalized_community_rating(Some(-0.1)), None);
    assert_eq!(normalized_community_rating(Some(77776.0)), None);
    assert_eq!(normalized_community_rating(Some(f32::NAN)), None);
}

#[test]
fn parental_rating_values_match_reference_emby_samples() {
    for (rating, expected) in [
        ("TV-Y", 1),
        ("TV-Y7", 3),
        ("TV-Y7-FV", 4),
        ("PG", 5),
        ("PG-13", 7),
        ("TV-14", 8),
        ("US:TV-14", 8),
        ("GB-15", 8),
        ("FR-16", 9),
        ("TV-MA", 9),
        ("NC-17", 10),
        ("RU-18+", 10),
        ("UR", 15),
        ("17", 17),
    ] {
        assert_eq!(parental_rating_value(Some(rating)), expected, "{rating}");
    }
    assert_eq!(parental_rating_value(None), 0);
    assert_eq!(parental_rating_value(Some("unrecognized")), 1000);
}

#[test]
fn parental_rating_limit_keeps_unrated_items_but_denies_negative_limit() {
    assert!(matches_parental_rating_limit(None, None));
    assert!(matches_parental_rating_limit(None, Some(0)));
    assert!(!matches_parental_rating_limit(Some("TV-MA"), Some(0)));
    assert!(matches_parental_rating_limit(Some("TV-MA"), Some(9)));
    assert!(!matches_parental_rating_limit(None, Some(-1)));
}

#[test]
fn child_items_inherit_their_series_rating_for_parental_checks() {
    assert!(!matches_inherited_parental_rating_limit(
        None,
        Some("16"),
        Some(0)
    ));
    assert!(matches_inherited_parental_rating_limit(
        None,
        Some("16"),
        Some(16)
    ));
    assert!(matches_inherited_parental_rating_limit(
        Some("TV-Y"),
        Some("TV-MA"),
        Some(1)
    ));
    let sql = inherited_parental_rating_value_sql("episode");
    assert!(sql.contains("episode.series_id"));
    assert!(sql.contains("series_entity.type = 'Series'"));

    let official_rating_sql = inherited_official_rating_sql("episode");
    assert!(official_rating_sql.contains("episode.series_id"));
    assert!(official_rating_sql.contains("NULLIF(BTRIM(episode.official_rating), '')"));
    assert!(official_rating_sql.contains("series_entity.type = 'Series'"));
}

#[test]
fn derived_total_from_page_skips_count_only_when_exact() {
    use super::query::derived_total_from_page;

    assert_eq!(derived_total_from_page(0, None, 3), Some(3));
    assert_eq!(derived_total_from_page(0, Some(50), 12), Some(12));
    assert_eq!(derived_total_from_page(0, Some(50), 50), None);
    assert_eq!(derived_total_from_page(0, Some(0), 0), None);
    assert_eq!(derived_total_from_page(50, Some(50), 12), Some(62));
    assert_eq!(derived_total_from_page(50, Some(50), 0), None);
    assert_eq!(derived_total_from_page(50, None, 12), None);
}

#[test]
fn probe_preserves_external_subtitles_and_syncs_source_streams() {
    use serde_json::json;
    let mut sources = json!([{"Id": "first"}, {"Id": "second"}]);
    let probed = json!([{"Index": 0, "Type": "Video"}, {"Index": 1, "Type": "Audio"}]);
    let merged = super::write::merge_external_subtitles(
        &probed,
        vec![
            json!({"Index": 0, "Type": "Subtitle", "IsExternal": true, "Path": "sidecar.srt"}),
            json!({"Index": 9, "Type": "Subtitle", "Path": "upload.srt"}),
            json!({"Index": 3, "Type": "Subtitle", "Path": "sidecar.srt"}),
            json!({"Index": 4, "Type": "Subtitle"}),
        ],
    );
    assert_eq!(merged.as_array().unwrap().len(), 4);
    assert_eq!(merged[2]["Index"], 2);
    assert_eq!(merged[3]["Index"], 9);
    super::write::sync_source_streams(&mut sources, &merged);
    assert_eq!(sources[0]["MediaStreams"], merged);
    assert_eq!(sources[1]["MediaStreams"], merged);
}

#[test]
fn virtual_rule_disables_fast_path_and_compact_library_total() {
    use super::query::{
        VirtualLibraryQuery, can_use_entity_primary_version_fast_path, compact_library_total_type,
        hdr_stream_predicate_sql, virtual_pool_order_sql, virtual_rule_has_predicates,
    };
    use super::sort::{SortDirection, SqlSortTerm};

    let mut query = ItemQuery {
        library_id: Some(10),
        item_type: Some("Movie".into()),
        is_folder: Some(false),
        collapse_media_versions: true,
        ..Default::default()
    };
    assert_eq!(compact_library_total_type(&query), Some("Movie"));
    assert!(can_use_entity_primary_version_fast_path(&query, true));

    query.virtual_rule = Some(VirtualLibraryQuery::default());
    assert_eq!(compact_library_total_type(&query), None);
    assert!(!can_use_entity_primary_version_fast_path(&query, true));

    let hdr = hdr_stream_predicate_sql("version.media_streams", "hdr").unwrap();
    assert!(hdr.contains("version.media_streams"));
    assert!(hdr.contains("dolbyvision"));
    let dv = hdr_stream_predicate_sql("epv.media_streams", "dolby_vision").unwrap();
    assert!(dv.contains("epv.media_streams"));
    assert!(dv.contains("dovi"));
    let hdr10 = hdr_stream_predicate_sql("version.media_streams", "hdr10").unwrap();
    assert!(hdr10.contains("hdr10%"));
    assert!(hdr_stream_predicate_sql("version.media_streams", "any").is_none());

    let mut vr = VirtualLibraryQuery::default();
    assert!(!virtual_rule_has_predicates(&vr, false));
    vr.rule_is_played = Some(false);
    assert!(!virtual_rule_has_predicates(&vr, false));
    assert!(virtual_rule_has_predicates(&vr, true));

    let terms = vec![SqlSortTerm::column(
        "media_items.community_rating",
        SortDirection::Descending,
    )];
    let default_order = virtual_pool_order_sql(&vr, &terms, "", "DESC");
    assert!(default_order.starts_with("_v_pin_rank ASC, _v_pin_pos ASC, _sort_0 DESC NULLS LAST"));

    vr.deterministic_random_seed = Some("vl:1:day:2026-01-02".into());
    let random_order = virtual_pool_order_sql(&vr, &terms, "page.", "DESC");
    assert_eq!(
        random_order,
        "page._v_pin_rank ASC, page._v_pin_pos ASC, page._v_rand_hash ASC, page._selected_version_id ASC"
    );

    vr.taste_profile = Some(super::taste::UserTasteProfile::default());
    let taste_order = virtual_pool_order_sql(&vr, &terms, "page.", "DESC");
    assert_eq!(
        taste_order,
        "page._v_pin_rank ASC, page._v_pin_pos ASC, page._v_taste_score DESC, page._v_rand_hash ASC, page._selected_version_id DESC"
    );
}
